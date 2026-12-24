//! 给 /dsadmin 状态 看的现状，以及每一轮的结果记录。
use super::{
    Engine,
    channel::{Room, sql_id},
    proactive::{BubbleStatus, Mode, Policy},
    round::Round,
};
use crate::{actions::Action, models::Completion, settings::Context, textutil::one_line};
use rusqlite::Result;
use serde_json::Value;

pub struct Status {
    pub following: bool,
    pub bubble: Option<BubbleStatus>,
    pub next_check_in: Option<f64>,
    pub pending: usize,
    pub last_speak_ago: Option<f64>,
    pub last_decision: String,
    /// 余额不足或 key 不对，先停一阵。
    pub paused: bool,
    pub send_blocked: bool,
    pub media_blocked_for: f64,
    pub can_search: bool,
    pub can_find_images: bool,
    pub links_mode: &'static str,
    /// 本服务器的、通用的各有几张。
    pub memes: (usize, usize),
    /// 点歌开着时，现在在放什么。用不了时是原因。
    pub music: std::result::Result<Option<String>, String>,
    /// 平时整理记忆时会不会把这里聊的记进人设卡、长期记忆。
    pub review_here: bool,
    pub sync_paused: bool,
}

impl Status {
    fn new() -> Self {
        Self {
            following: false,
            bubble: None,
            next_check_in: None,
            pending: 0,
            last_speak_ago: None,
            last_decision: String::new(),
            paused: false,
            send_blocked: false,
            media_blocked_for: 0.,
            can_search: false,
            can_find_images: false,
            links_mode: "off",
            memes: (0, 0),
            music: Err(String::new()),
            review_here: false,
            sync_paused: false,
        }
    }
}

impl Engine<'_> {
    /// 余额不足或 key 无效，暂时不调用模型。
    pub(crate) fn paused(&self, now: f64) -> bool {
        now < self.paused_until
    }

    pub fn status(&mut self, place: Context, now: f64) -> Result<Status> {
        let (Some(channel), Some(guild)) = (place.channel_id, place.guild_id) else {
            return Ok(Status::new());
        };
        let view = self.settings.view(place);
        let on = |key| view.get(key).and_then(Value::as_bool) == Some(true);
        let number = |key| view.get(key).and_then(Value::as_u64).unwrap_or(0);
        let ec = &self.cfg.engine;
        let mut s = Status {
            paused: self.paused(now),
            ..Status::new()
        };
        if let Some(f) = &self.tools {
            f.describe(guild, &mut s);
            s.can_search &= on("web_search")
                && number("daily_search_limit") > 0
                && ec.max_searches_per_round > 0;
            s.can_find_images &= on("images")
                && on("vision")
                && number("daily_image_limit") > 0
                && ec.image_candidates > 0;
            if !on("links") || ec.max_links_per_round == 0 || ec.daily_link_limit == 0 {
                s.links_mode = "off";
            }
            s.music = match &f.voice {
                Some(v) if v.failed() => Err("点歌的程序正在重启".into()),
                Some(v) => Ok(v.status(guild)),
                None => Err(f.music_problem.clone()),
            };
        }
        let policy = Policy::new(self.store, self.cfg, &view, sql_id(channel)?, false)?;
        if let Some(st) = self.channels.get_mut(&channel) {
            s.following = st.schedule.following_now(&policy, now);
            s.bubble = st.schedule.bubble_status(&policy, now, (self.roll)())?;
            s.next_check_in = (st.schedule.next_check_at > 0.)
                .then_some((st.schedule.next_check_at - now).max(0.));
            s.last_speak_ago = st.schedule.spoke_ago(now);
            s.send_blocked = st.schedule.send_blocked(now);
            s.pending = st.queue.messages.len();
            s.last_decision.clone_from(&st.decision);
            s.media_blocked_for = (st.media_blocked_until - now).max(0.);
        }
        let room = Room {
            id: channel,
            guild,
            parent: place.parent_id,
            category: place.category_id,
            dm: None,
        };
        let access = self.review_access_at(room);
        s.review_here = access.0 || access.1;
        s.sync_paused =
            self.store.sync_of(sql_id(channel)?)?.is_some() && !self.public_at(channel, guild);
        Ok(s)
    }

    /// 记下这个频道最近一次的决定，状态里看得到，日志里也写一行。
    pub(super) fn decided(&mut self, room: Room, text: String) {
        if let Some(st) = self.channels.get_mut(&room.id) {
            st.decision = text;
        }
    }

    /// 日志里的频道名。私信不写是谁。
    pub(super) fn log_name(&self, room: Room) -> String {
        let guild = (self.guild_names.get(&(room.guild as i64)))
            .map_or_else(|| room.guild.to_string(), |s| one_line(s, 30));
        if room.dm.is_some() {
            return format!("[{guild} 私信]");
        }
        let channel = (self.places.get(&room.id))
            .map_or_else(|| room.id.to_string(), |(p, _)| one_line(&p.name, 30));
        format!("[{guild} #{channel}]")
    }

    /// 一轮结束：说了什么、花了多少。带着人设卡、私信记忆或在私信里时不写想法，里面可能引用了它们。
    pub(super) fn log_round(
        &mut self,
        round: &Round,
        outcome: &str,
        actions: &[Action],
        completion: &Completion,
    ) {
        let room = round.lease.room;
        let private = room.dm.is_some() || round.memory.has_private();
        let thought = completion.reasoning.as_deref().unwrap_or_default();
        let mut text = describe(round.mode, outcome, actions);
        if !private && !thought.is_empty() {
            text.push_str(&format!("（想法：{}）", one_line(thought, 80)));
        }
        let usage = completion.usage;
        crate::info!(
            "{} {} → {outcome} | 输入 {}（命中 {}）输出 {} | ${:.5} | {}",
            self.log_name(room),
            match round.mode {
                Mode::Mention => "点名",
                Mode::Bubble => "冒泡",
                Mode::Proactive => "主动",
            },
            usage.prompt_tokens,
            usage.hit,
            usage.output,
            round.spent,
            if private {
                "（附着人设卡或私信记忆，想法略）".to_owned()
            } else {
                one_line(thought, 160)
            }
        );
        self.decided(room, text);
    }
}

fn describe(mode: Mode, outcome: &str, actions: &[Action]) -> String {
    let said = actions.iter().find_map(|a| match a {
        Action::Reply { messages, .. } => messages.first(),
        _ => None,
    });
    let text = match outcome {
        "reply" | "recited" if said.is_some() => {
            format!("说了：{}", one_line(said.unwrap(), 40))
        }
        "reply" => actions
            .iter()
            .find_map(|a| match a {
                Action::Pick { .. } => Some("发了一张网上找的图".to_owned()),
                Action::Sticker { name, .. } => Some(format!("发了贴图：{}", one_line(name, 40))),
                Action::Meme { name, .. } => Some(format!("发了表情包：{}", one_line(name, 40))),
                _ => None,
            })
            .unwrap_or_else(|| "说了话".into()),
        "react" => {
            let all: Vec<_> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::React { emoji, .. } => Some(emoji.as_str()),
                    _ => None,
                })
                .collect();
            format!("加了表情 {}", all.join(" "))
        }
        "recited" => "照念了人设卡，没发".into(),
        _ => "没说话".into(),
    };
    let who = if mode == Mode::Mention {
        "被点名"
    } else {
        "主动判断"
    };
    format!("{who}，{text}")
}
