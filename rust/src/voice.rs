//! 语音频道状态及队列共用文字 Bot 的 Gateway。子进程没有登录凭据，也不能选择其他频道。
mod process;
#[cfg(test)]
mod tests;

use crate::{
    actions::{MusicOp, Removal},
    discord::{
        commands::{self, Interaction},
        gateway::{Event, VoiceState},
        id,
    },
    music::{Effect, Player},
};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::HashSet, path::Path, rc::Rc};
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct Voice(Rc<RefCell<Room>>);

#[derive(Clone, Copy)]
pub struct Scope {
    pub application: u64,
    pub guild: u64,
    pub channel: u64,
    pub text: u64,
}

struct Room {
    scope: Scope,
    worker: mpsc::Sender<Value>,
    gateway: mpsc::Sender<VoiceState>,
    player: Player,
    listeners: HashSet<u64>,
    ready: bool,
    valid: bool,
    wanted: bool,
    joined: bool,
    connected: bool,
    stopped: bool,
    notices: Vec<(u64, String)>,
}

impl Voice {
    pub async fn launch(
        scope: Scope,
        root: Option<&Path>,
        gateway: mpsc::Sender<VoiceState>,
        events: mpsc::Sender<Event>,
    ) -> Result<Self, &'static str> {
        if let Some(path) = root
            && (!path.is_absolute() || !path.is_dir() || path.is_symlink())
        {
            return Err("曲库必须是已授权的本地目录绝对路径");
        }
        let worker = process::launch(scope.application, root, events).await?;
        let player = Player::new(root.unwrap_or_else(|| Path::new("")));
        Ok(Self::new(scope, worker, gateway, player))
    }
    fn new(
        scope: Scope,
        worker: mpsc::Sender<Value>,
        gateway: mpsc::Sender<VoiceState>,
        player: Player,
    ) -> Self {
        Self(Rc::new(RefCell::new(Room {
            scope,
            worker,
            gateway,
            player,
            listeners: HashSet::new(),
            ready: false,
            valid: false,
            wanted: false,
            joined: false,
            connected: false,
            stopped: false,
            notices: vec![],
        })))
    }
    pub fn enabled(&self, guild: u64, channel: u64) -> bool {
        let r = self.0.borrow();
        r.ready
            && r.scope.guild == guild
            && r.scope.text == channel
            && !r.stopped
            && r.player.available()
    }
    pub fn status(&self, guild: u64) -> Option<String> {
        self.0.borrow().player.status(guild)
    }
    pub fn request(&self, guild: u64, text: u64, user: u64, ops: &[MusicOp], at: f64) -> String {
        if !self.enabled(guild, text) {
            return "点歌没有启用，或本地曲库中没有可用的音频。".into();
        }
        let mut r = self.0.borrow_mut();
        let channel = r.listeners.contains(&user).then_some(r.scope.channel);
        let update = r.player.batch(guild, channel, user, text, ops, at);
        r.apply(update.effects);
        if r.stopped {
            "语音连接已经中断，请稍后再试。".into()
        } else {
            update.text
        }
    }
    /// 管理员禁用文字频道后，同一语音频道的听众仍可结束已有播放并让 Bot 退出。
    pub(crate) fn can_stop_here(&self, i: &Interaction) -> bool {
        let r = self.0.borrow();
        i.kind == 2
            && i.path == "停止"
            && i.guild == Some(r.scope.guild)
            && i.channel == r.scope.text
            && r.wanted
            && r.listeners.contains(&i.user)
    }
    pub fn slash(&self, i: &Interaction, at: f64) -> Value {
        let Some(gid) = i.guild else {
            return commands::reply("请在服务器内使用点歌命令。");
        };
        let q = i.options["歌"].as_str().unwrap_or_default().trim();
        if i.kind == 4 {
            let choices = if i.path == "删除" && self.enabled(gid, i.channel) {
                self.0
                    .borrow()
                    .player
                    .choices(gid, q)
                    .into_iter()
                    .map(|(name, value)| json!({"name":name,"value":value}))
                    .collect()
            } else {
                vec![]
            };
            return commands::choices(choices);
        }
        let op = match i.path.as_str() {
            "播放" if !q.is_empty() => MusicOp::Play(q.into()),
            "切歌" => MusicOp::Skip,
            "暂停" => MusicOp::Pause,
            "继续" => MusicOp::Resume,
            "停止" => MusicOp::Stop,
            "队列" => MusicOp::Queue,
            "清空" => MusicOp::Clear,
            "删除" => MusicOp::Remove(if q.is_empty() {
                Removal::Latest
            } else {
                Removal::Query(q.into())
            }),
            _ => return commands::reply("请重新选择点歌命令。"),
        };
        commands::reply(self.request(gid, i.channel, i.user, &[op], at))
    }
    pub fn observe(&self, kind: &str, v: &Value, at: f64) {
        let mut r = self.0.borrow_mut();
        if r.stopped {
            // 语音进程异常退出后，主网关仍会确认离开。只接收本 Bot 的退出回执。
            if kind == "VOICE_STATE_UPDATE"
                && id(&v["guild_id"]) == Some(r.scope.guild)
                && id(&v["user_id"]) == Some(r.scope.application)
                && v.get("channel_id").is_some_and(Value::is_null)
            {
                r.joined = false;
            }
            return;
        }
        let Scope {
            guild,
            channel,
            application,
            ..
        } = r.scope;
        match kind {
            "READY" => {
                if id(&v["user"]["id"]) != Some(application) {
                    r.fail();
                    return;
                }
                if r.wanted {
                    r.leave();
                }
                r.ready = false;
                r.valid = false;
                r.listeners.clear();
            }
            "GUILD_CREATE" if id(&v["id"]) == Some(guild) => {
                r.ready = v["unavailable"] != true
                    && v["channels"].as_array().is_some_and(|cs| {
                        cs.iter()
                            .any(|c| id(&c["id"]) == Some(channel) && c["type"] == 2)
                    });
                r.valid = r.ready;
                r.listeners.clear();
                for item in v["voice_states"].as_array().into_iter().flatten() {
                    r.member(item);
                }
                if !r.ready && r.wanted {
                    r.leave();
                }
            }
            "DISCONNECTED" => {
                r.ready = false;
                let effects = r.player.disconnected(guild, at);
                r.apply(effects);
            }
            "RESUMED" => {
                r.ready = r.valid;
                if r.ready && r.connected && r.joined && r.wanted {
                    let effects = r.player.connected(guild, channel, at);
                    r.apply(effects);
                }
            }
            "GUILD_DELETE" if id(&v["id"]) == Some(guild) => {
                r.ready = false;
                r.valid = false;
                r.listeners.clear();
                r.leave();
            }
            "CHANNEL_DELETE" | "CHANNEL_UPDATE"
                if id(&v["id"]) == Some(channel)
                    && (kind == "CHANNEL_DELETE" || v["type"] != 2) =>
            {
                r.ready = false;
                r.valid = false;
                r.leave();
            }
            "VOICE_STATE_UPDATE" if id(&v["guild_id"]) == Some(guild) => {
                r.member(v);
                if id(&v["user_id"]) == Some(application) {
                    r.joined = id(&v["channel_id"]) == Some(channel);
                    if v["channel_id"] != Value::Null && !r.joined {
                        r.leave();
                        r.change(None);
                        return;
                    }
                    if !r.joined {
                        r.connected = false;
                    }
                    // 只给语音库传递本 Bot 的会话，不传成员资料。
                    r.send(
                        json!({"op":"state","data":{"guild_id":v["guild_id"],"user_id":v["user_id"],
                         "session_id":v["session_id"],"channel_id":v["channel_id"]}}),
                    );
                }
            }
            "VOICE_SERVER_UPDATE" if id(&v["guild_id"]) == Some(guild) && r.wanted => {
                r.send(json!({"op":"server","data":{"guild_id":v["guild_id"],"token":v["token"],"endpoint":v["endpoint"]}}));
            }
            "VOICE_WORKER" if id(&v["guild_id"]) == Some(guild) => r.worker_event(v, at),
            "VOICE_WORKER_EXIT" => r.fail(),
            _ => {}
        }
    }
    pub fn tick(&self, at: f64) -> Vec<(u64, String)> {
        let mut r = self.0.borrow_mut();
        let gid = r.scope.guild;
        let count = r.listeners.len();
        let effects = r.player.tick(gid, count, at);
        r.apply(effects);
        std::mem::take(&mut r.notices)
    }
    pub fn leave(&self) {
        self.0.borrow_mut().leave();
    }
    pub fn active(&self) -> bool {
        let r = self.0.borrow();
        r.wanted || r.joined
    }
    pub fn connected(&self) -> bool {
        let r = self.0.borrow();
        r.connected && r.joined && r.wanted && r.ready && !r.stopped
    }
    pub fn failed(&self) -> bool {
        self.0.borrow().stopped
    }
    /// 空曲库的联调只建立语音会话，不向子进程传递任何文件。
    pub fn probe(&self) -> Result<(), &'static str> {
        let mut r = self.0.borrow_mut();
        if !r.ready || r.stopped || r.player.available() {
            return Err("测试语音频道不可用");
        }
        let channel = r.scope.channel;
        r.apply(vec![Effect::Join { channel }]);
        Ok(())
    }
}
impl Room {
    fn member(&mut self, v: &Value) {
        if let Some(u) = id(&v["user_id"])
            && u != self.scope.application
        {
            if id(&v["channel_id"]) == Some(self.scope.channel)
                && v["bot"] != true
                && v["member"]["user"]["bot"] != true
            {
                self.listeners.insert(u);
            } else {
                self.listeners.remove(&u);
            }
        }
    }
    fn fail(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.player.leave(self.scope.guild);
        if self.wanted || self.joined {
            let _ = self.gateway.try_send(VoiceState {
                guild: self.scope.guild,
                channel: None,
            });
            self.notices
                .push((self.scope.text, "语音连接中断，点歌已停止。".into()));
        }
        self.wanted = false;
        self.connected = false;
    }
    fn change(&mut self, channel: Option<u64>) {
        if self
            .gateway
            .try_send(VoiceState {
                guild: self.scope.guild,
                channel,
            })
            .is_err()
        {
            self.fail();
        }
    }
    fn send(&mut self, mut msg: Value) {
        if self.stopped {
            return;
        }
        msg["guild_id"] = self.scope.guild.into();
        if self.worker.try_send(msg).is_err() {
            self.fail();
        }
    }
    fn leave(&mut self) {
        self.player.leave(self.scope.guild);
        if self.wanted || self.joined {
            self.send(json!({"op":"leave"}));
            self.wanted = false;
        }
    }
    fn apply(&mut self, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Join { channel } if channel == self.scope.channel => {
                    self.wanted = true;
                    self.send(json!({"op":"join","channel_id":channel}));
                }
                Effect::Play { id, path } if self.connected && self.joined && self.wanted => {
                    self.send(json!({"op":"play","id":id,"path":path}))
                }
                Effect::Stop => self.send(json!({"op":"stop"})),
                Effect::Pause => self.send(json!({"op":"pause"})),
                Effect::Resume => self.send(json!({"op":"resume"})),
                Effect::Leave => self.leave(),
                Effect::Notice { channel, text } if channel == self.scope.text => {
                    self.notices.push((channel, text))
                }
                _ => {}
            }
        }
    }
    fn worker_event(&mut self, v: &Value, at: f64) {
        let g = self.scope.guild;
        let c = self.scope.channel;
        let effects = match v["op"].as_str() {
            Some("gateway") => {
                if v.get("channel_id").is_some_and(Value::is_null) {
                    self.change(None);
                } else if self.wanted && id(&v["channel_id"]) == Some(c) {
                    self.change(Some(c));
                }
                return;
            }
            Some("connected") if id(&v["channel_id"]) == Some(c) && self.wanted && self.joined => {
                self.connected = true;
                if self.ready {
                    self.player.connected(g, c, at)
                } else {
                    vec![]
                }
            }
            Some("reconnecting") => {
                self.connected = false;
                self.player.disconnected(g, at)
            }
            Some("disconnected") => {
                self.connected = false;
                if self.wanted {
                    self.wanted = false;
                    self.notices
                        .push((self.scope.text, "语音连接已断开，播放队列已清空。".into()));
                    if self.joined {
                        self.change(None);
                    }
                }
                self.player.leave(g)
            }
            Some("ended") if self.wanted => {
                let Some(id) = v["id"].as_u64() else { return };
                self.player.ended(g, id, v["ok"] == true, at)
            }
            _ => return,
        };
        self.apply(effects)
    }
}
