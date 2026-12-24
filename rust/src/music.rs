//! 按服务器隔离的只读曲库和播放队列。
//! 事件循环串行提交命令和回调，语音层按顺序执行效果。排队编号跨重连不变，
//! 每次实际启动都有新的播放 ID，过期的异步回调不会切掉下一首。
mod library;
mod selection;

use crate::actions::MusicOp;
use library::{Library, Song};
use selection::Round;
pub use selection::positions;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    io,
    path::PathBuf,
    sync::Arc,
};

const IDLE_LEAVE: f64 = 300.;
const ALONE_LEAVE: f64 = 120.;
const STUCK_LEAVE: f64 = 60.;
const EMPTY: &str = "现在没在放歌";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Join {
        channel: u64,
    },
    /// 仅含经过校验的单个文件名。语音层必须在曲库根目录内安全打开。
    Play {
        id: u64,
        path: PathBuf,
    },
    Pause,
    Resume,
    /// 也取消仍在准备的播放任务。
    Stop,
    Leave,
    Notice {
        channel: u64,
        text: String,
    },
}
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub text: String,
    pub effects: Vec<Effect>,
}

#[derive(Clone)]
struct Track {
    serial: u64,
    user: u64,
    song: Arc<Song>,
}
struct Room {
    channel: u64,
    text: u64,
    queue: VecDeque<Track>,
    current: Option<Track>,
    playing: Option<u64>,
    paused: bool,
    disconnected: Option<f64>,
    idle: Option<f64>,
    alone: Option<f64>,
}

impl Room {
    fn joining(channel: u64, text: u64, now: f64) -> Self {
        Self {
            channel,
            text,
            queue: VecDeque::new(),
            current: None,
            playing: None,
            paused: false,
            disconnected: Some(now),
            idle: None,
            alone: None,
        }
    }
    fn head(&self) -> Option<&Track> {
        self.current.as_ref().or(self.queue.front())
    }
    fn is_current(&self, id: u64) -> bool {
        self.current.as_ref().is_some_and(|t| t.serial == id)
    }
    fn contains(&self, id: u64) -> bool {
        self.is_current(id) || self.queue.iter().any(|t| t.serial == id)
    }
    fn promote(&mut self, now: f64) {
        if self.current.is_none() && self.disconnected.is_none() {
            self.current = self.queue.pop_front();
        }
        if self.head().is_none() {
            self.idle.get_or_insert(now);
        } else {
            self.idle = None;
        }
    }
    fn drop_current(&mut self) {
        self.current = None;
        self.playing = None;
        self.paused = false;
    }
    fn queue_text(&self) -> String {
        if self.head().is_none() {
            return EMPTY.to_owned();
        }
        let mut lines = vec![];
        if let Some(t) = &self.current {
            let status = if self.disconnected.is_some() {
                "重连中"
            } else if self.paused {
                "暂停中"
            } else {
                "正在放"
            };
            lines.push(format!("{status}：{}", t.song.label()));
        }
        for (i, t) in self.queue.iter().take(15).enumerate() {
            lines.push(format!("{}. {}", i + 1, t.song.label()));
        }
        if self.queue.len() > 15 {
            lines.push(format!("……后面还有 {} 首", self.queue.len() - 15))
        }
        lines.join("\n")
    }
    fn control(
        &mut self,
        op: &MusicOp,
        user: u64,
        round: &Round,
        now: f64,
    ) -> Result<String, String> {
        let head = self.head().ok_or(EMPTY)?;
        let (picked, reason) = match op {
            MusicOp::Pause | MusicOp::Resume => {
                let current = self.current.as_ref().ok_or("第一首还没开始放")?;
                let pause = matches!(op, MusicOp::Pause);
                if self.paused == pause {
                    return Err(if pause {
                        "已经暂停了"
                    } else {
                        "没有暂停，正在放"
                    }
                    .into());
                }
                self.paused = pause;
                return Ok(format!(
                    "{}{}",
                    if pause { "暂停了" } else { "继续放" },
                    current.song.label()
                ));
            }
            MusicOp::Skip => {
                if round.playing() != Some(head.serial) {
                    return Err("要切的那首已经不在放了".into());
                }
                (vec![head.serial], String::new())
            }
            MusicOp::Clear => (round.queued(), String::new()),
            MusicOp::Remove(which) => round.select(self, user, which)?,
            _ => unreachable!(),
        };
        let ids = picked.into_iter().collect::<HashSet<_>>();
        let first = ids.contains(&head.serial);
        let title = head.song.label();
        let take_current = self
            .current
            .as_ref()
            .is_some_and(|t| ids.contains(&t.serial));
        let mut gone = vec![];
        self.queue.retain(|t| {
            let keep = !ids.contains(&t.serial);
            if !keep {
                gone.push(t.song.label())
            }
            keep
        });
        if take_current {
            self.drop_current()
        }
        self.promote(now);
        let mut parts = vec![];
        if matches!(op, MusicOp::Clear) {
            let count = gone.len() + usize::from(take_current);
            if count == 0 {
                return Err("后面没有排着的歌".into());
            }
            parts.push(format!("清掉了之前排着的 {count} 首"));
        } else if matches!(op, MusicOp::Skip) || take_current {
            parts.push(format!("跳过了{title}"));
        }
        if matches!(op, MusicOp::Remove(_)) && !gone.is_empty() {
            let n = gone.len();
            parts.push(if n == 1 {
                format!("从队列里删掉了{}", gone[0])
            } else {
                format!(
                    "从队列里删掉了 {n} 首：{}{}",
                    gone[..n.min(5)].join("、"),
                    if n > 5 { "等" } else { "" }
                )
            })
        }
        if first {
            parts.push(self.head().map_or_else(
                || "后面没有歌了".to_string(),
                |t| format!("接下来放{}", t.song.label()),
            ));
        }
        if !reason.is_empty() {
            parts.push(reason)
        }
        Ok(parts.join("；"))
    }
}

pub struct Player {
    library: Library,
    rooms: BTreeMap<u64, Room>,
    serial: u64,
    attempt: u64,
}

impl Player {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            library: Library::new(root.into()),
            rooms: BTreeMap::new(),
            // 重启前已展开的自动补全值不能指向重启后新排的同一位置。
            serial: u64::from(rand::random::<u32>()) << 32,
            attempt: 0,
        }
    }
    pub fn available(&self) -> bool {
        self.library.available()
    }
    pub fn reload(&mut self) -> io::Result<usize> {
        self.library.reload()
    }
    pub fn guilds(&self) -> Vec<u64> {
        self.rooms.keys().copied().collect()
    }
    pub fn channel(&self, guild: u64) -> Option<u64> {
        self.rooms.get(&guild).map(|g| g.channel)
    }
    pub fn status(&self, guild: u64) -> Option<String> {
        let g = self.rooms.get(&guild)?;
        let t = g.current.as_ref()?;
        let state = if g.disconnected.is_some() {
            "重连中"
        } else if g.paused {
            "暂停在"
        } else {
            "正在放"
        };
        let tail = if g.queue.is_empty() {
            String::new()
        } else {
            format!("，后面还有 {} 首", g.queue.len())
        };
        Some(format!("语音频道{state}：{}{tail}", t.song.label()))
    }
    pub fn choices(&self, guild: u64, typed: &str) -> Vec<(String, String)> {
        self.rooms
            .get(&guild)
            .map(|g| selection::choices(g, typed))
            .unwrap_or_default()
    }
    pub fn request(
        &mut self,
        guild: u64,
        voice: Option<u64>,
        user: u64,
        text: u64,
        op: &MusicOp,
        now: f64,
    ) -> Update {
        self.batch(guild, voice, user, text, std::slice::from_ref(op), now)
    }
    /// 同一轮的编号和清空目标以本轮开始前为准。等全部操作完成才切换实际播放，
    /// 避免“点一首再删掉”短暂启动一个随后又得取消的任务。
    pub fn batch(
        &mut self,
        guild: u64,
        voice: Option<u64>,
        user: u64,
        text: u64,
        ops: &[MusicOp],
        now: f64,
    ) -> Update {
        let mut round = Round::snapshot(self.rooms.get(&guild));
        let before = self
            .rooms
            .get(&guild)
            .map(|g| (g.channel, g.playing, g.paused));
        let mut lines = vec![];
        let mut stopped = false;
        for op in ops {
            let response = match op {
                MusicOp::Queue => continue,
                MusicOp::Play(query) => {
                    let result = self.add(guild, voice, user, text, query, now);
                    round.played(result.as_ref().ok().map(|(t, _)| t));
                    result.map(|(_, message)| message)
                }
                _ => match self.rooms.get_mut(&guild) {
                    None => Err(if *op == MusicOp::Stop {
                        "我没在语音频道里"
                    } else {
                        EMPTY
                    }
                    .into()),
                    Some(g) if voice != Some(g.channel) => {
                        Err("要在我放歌的语音频道里才能操作".into())
                    }
                    Some(_) if *op == MusicOp::Stop => {
                        self.rooms.remove(&guild);
                        stopped = true;
                        Ok("停了，我先离开语音频道".into())
                    }
                    Some(g) => g.control(op, user, &round, now),
                },
            };
            lines.push(response.unwrap_or_else(|err| err));
        }
        let mut effects = vec![];
        let after = self.rooms.get(&guild);
        if let Some((_, playing, paused)) = before {
            if playing.is_some() {
                match after {
                    Some(g) if g.playing == playing => {
                        if g.paused != paused {
                            effects.push(if g.paused {
                                Effect::Pause
                            } else {
                                Effect::Resume
                            })
                        }
                    }
                    _ => effects.push(Effect::Stop),
                }
            }
            if stopped || after.is_none() {
                effects.push(Effect::Leave)
            }
        }
        if let Some(g) = after
            && (stopped || before.is_none_or(|b| b.0 != g.channel))
        {
            if g.head().is_some() {
                effects.push(Effect::Join { channel: g.channel });
            } else {
                if !stopped && before.is_some() {
                    effects.push(Effect::Leave)
                }
                self.rooms.remove(&guild);
            }
        }
        effects.extend(self.start(guild, now, false));
        if ops.contains(&MusicOp::Queue) {
            lines.push(
                self.rooms
                    .get(&guild)
                    .map(Room::queue_text)
                    .unwrap_or_else(|| EMPTY.into()),
            )
        }
        Update {
            text: lines.join("\n"),
            effects,
        }
    }
    fn add(
        &mut self,
        guild: u64,
        voice: Option<u64>,
        user: u64,
        text: u64,
        query: &str,
        now: f64,
    ) -> Result<(Track, String), String> {
        let channel = voice
            .filter(|id| *id != 0)
            .ok_or("点歌的人要先进一个语音频道，我才知道去哪里放")?;
        if self
            .rooms
            .get(&guild)
            .is_some_and(|g| g.channel != channel && g.head().is_some())
        {
            return Err("我正在另一个语音频道放歌，过来一起听，或者等那边放完".into());
        }
        let song = self.library.find(query)?;
        let g = self
            .rooms
            .entry(guild)
            .or_insert_with(|| Room::joining(channel, text, now));
        if g.channel != channel {
            *g = Room::joining(channel, text, now)
        }
        g.text = text;
        g.alone = None;
        self.serial += 1;
        let track = Track {
            serial: self.serial,
            user,
            song,
        };
        let ahead = g.queue.len() + usize::from(g.current.is_some());
        let label = track.song.label();
        g.queue.push_back(track.clone());
        g.promote(now);
        let message = if ahead > 0 {
            format!("加进队列了（前面还有 {ahead} 首）：{label}")
        } else if g.disconnected.is_some() {
            format!("正在连接语音频道，准备播放{label}")
        } else {
            format!("准备播放{label}")
        };
        Ok((track, message))
    }

    fn start(&mut self, guild: u64, now: f64, announce: bool) -> Vec<Effect> {
        let mut effects = vec![];
        let Some(g) = self.rooms.get_mut(&guild) else {
            return effects;
        };
        if g.disconnected.is_some() || g.playing.is_some() {
            return effects;
        }
        // 不把排队期间已移走或改成链接的文件传给语音进程。
        let mut missing = 0;
        while let Some(t) = &g.current {
            if self.library.present(&t.song) {
                break;
            }
            g.drop_current();
            g.promote(now);
            missing += 1;
        }
        if missing > 0 {
            effects.push(Effect::Notice {
                channel: g.text,
                text: format!("{missing} 个文件已不可用，已跳过。"),
            });
        }
        if let Some(t) = &g.current {
            self.attempt += 1;
            g.playing = Some(self.attempt);
            effects.push(Effect::Play {
                id: self.attempt,
                path: PathBuf::from(&t.song.file),
            });
            if g.paused {
                effects.push(Effect::Pause)
            }
            if announce || missing > 0 {
                effects.push(Effect::Notice {
                    channel: g.text,
                    text: format!("接下来放{}", t.song.label()),
                })
            }
        }
        effects
    }

    pub fn connected(&mut self, guild: u64, channel: u64, now: f64) -> Vec<Effect> {
        let Some(g) = self.rooms.get_mut(&guild) else {
            return vec![];
        };
        if channel != g.channel || g.disconnected.take().is_none() {
            return vec![];
        }
        g.promote(now);
        self.start(guild, now, false)
    }
    /// 暂时断线时保留当前曲目，重连会分配新播放 ID。
    pub fn disconnected(&mut self, guild: u64, now: f64) -> Vec<Effect> {
        let Some(g) = self.rooms.get_mut(&guild) else {
            return vec![];
        };
        g.disconnected.get_or_insert(now);
        if g.playing.take().is_some() {
            vec![Effect::Stop]
        } else {
            vec![]
        }
    }
    pub fn ended(&mut self, guild: u64, id: u64, success: bool, now: f64) -> Vec<Effect> {
        let Some(g) = self.rooms.get_mut(&guild) else {
            return vec![];
        };
        if g.playing != Some(id) {
            return vec![];
        }
        let mut effects = vec![];
        if !success {
            effects.push(Effect::Notice {
                channel: g.text,
                text: "这首歌播放失败，已跳过。".into(),
            });
        }
        g.drop_current();
        g.promote(now);
        effects.extend(self.start(guild, now, true));
        effects
    }
    pub fn tick(&mut self, guild: u64, listeners: usize, now: f64) -> Vec<Effect> {
        let Some(g) = self.rooms.get_mut(&guild) else {
            return vec![];
        };
        if listeners == 0 {
            g.alone.get_or_insert(now);
        } else {
            g.alone = None
        }
        let warning = if g.disconnected.is_some_and(|at| now - at >= STUCK_LEAVE) {
            Some("语音一直连不上，我先离开了，播放队列已清空。")
        } else if g.alone.is_some_and(|at| now - at >= ALONE_LEAVE) {
            Some("语音频道里没人了，我先走了。")
        } else if g.idle.is_some_and(|at| now - at >= IDLE_LEAVE) {
            None
        } else {
            return vec![];
        };
        let channel = g.text;
        let mut effects = self.leave(guild);
        if let Some(text) = warning {
            effects.push(Effect::Notice {
                channel,
                text: text.into(),
            })
        }
        effects
    }
    pub fn leave(&mut self, guild: u64) -> Vec<Effect> {
        let Some(g) = self.rooms.remove(&guild) else {
            return vec![];
        };
        let mut effects = vec![];
        if g.playing.is_some() {
            effects.push(Effect::Stop)
        }
        effects.push(Effect::Leave);
        effects
    }
}
