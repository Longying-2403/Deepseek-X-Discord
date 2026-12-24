//! 整理输入只取可见发言。预先编号的旧消息仍要核对作者与来源。
use super::{Engine, Room};
use crate::{
    models::{ChannelInfo, ChatMessage, Role},
    prompts::{SUMMARY_SYNC_NOTE, SUMMARY_SYSTEM, SYNC_BOT_NAME, format_prompt},
    render::{assistant_text, content_tokens, drop_local, own_text, review_bot_lines, review_text},
    settings::Scope,
    store::chat::{Conversation, Turn},
};
use rusqlite::Result;
use serde_json::Value;
use std::collections::BTreeMap;

/// 只删除完整轮。普通压缩先等较旧的记录占到一半，并保留最近六轮。
pub fn plan_compaction(turns: &[Turn], force: bool) -> usize {
    let n = turns.len() / 2 * 2;
    let eligible = n.saturating_sub(if force { 2 } else { 12 });
    if eligible == 0 {
        return 0;
    }
    let weights: Vec<_> = turns[..n]
        .iter()
        .map(|t| content_tokens(&t.content))
        .collect();
    let half = weights.iter().sum::<u64>().div_ceil(2);
    let mut total = 0;
    for i in (0..eligible).step_by(2) {
        total += weights[i] + weights[i + 1];
        if total >= half {
            return i + 2;
        }
    }
    if force { eligible } else { 0 }
}

pub(super) fn summary(
    conv: &Conversation,
    count: usize,
    limit: usize,
    bot: &str,
) -> Vec<ChatMessage> {
    let linked = conv.channel_id < 0;
    let name = if linked { SYNC_BOT_NAME } else { bot };
    let mut lines = Vec::new();
    for t in &conv.turns[..count] {
        if t.role == "user" {
            lines.push(if linked {
                own_text(&drop_local(&t.content, true))
            } else {
                own_text(&t.content)
            });
        } else if t.role == "assistant" {
            let mut raw = t
                .content
                .as_str()
                .map_or_else(|| t.content.to_string(), String::from);
            if linked {
                // 组摘要不会随个人授权变化而重写。不能留下只给来源服看的查卡动作和记忆正文。
                let Ok(mut obj) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if let Some(actions) = obj["actions"].as_array_mut() {
                    actions.retain(|a| !matches!(a["type"].as_str(), Some("who" | "memory")));
                }
                raw = obj.to_string();
            }
            let said = assistant_text(&raw, name);
            if !said.is_empty() {
                lines.push(said);
            }
        }
    }
    let mut system = format_prompt(
        SUMMARY_SYSTEM,
        &[("name", name), ("limit", &limit.to_string())],
    );
    if linked {
        system.push_str(SUMMARY_SYNC_NOTE);
    }
    let old = conv
        .summary
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("（无）");
    let input = format!("【旧摘要】\n{old}\n\n【聊天记录】\n{}", lines.join("\n"));
    vec![
        ChatMessage::new(Role::System, system),
        ChatMessage::new(Role::User, input),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Access {
    pub cards: bool,
    pub memory: bool,
    pub private: bool,
}

impl Access {
    pub fn both(self, other: Self) -> Self {
        Self {
            cards: self.cards && other.cards,
            memory: self.memory && other.memory,
            private: self.private && other.private,
        }
    }
    pub fn any(self) -> bool {
        self.cards || self.memory || self.private
    }
}

#[derive(Clone)]
pub(super) struct Source {
    pub room: Room,
    pub access: Access,
    pub info: ChannelInfo,
    pub joined: Option<i64>,
}

#[derive(Clone)]
pub(super) struct Chunk {
    pub source: Source,
    pub start: f64,
    pub ids: Vec<i64>,
    pub lines: Vec<String>,
    pub sids: Vec<i64>,
    pub authors: BTreeMap<i64, (i64, String)>,
    /// 短编号对应的 Discord 消息，删改时只拿掉那几条。
    pub messages: BTreeMap<i64, u64>,
}

fn sid(line: &str) -> Option<i64> {
    let (id, _) = line.strip_prefix('#')?.split_once(' ')?;
    (id.len() <= 9 && id.bytes().all(|c| c.is_ascii_digit())).then(|| id.parse().ok())?
}

impl Chunk {
    pub fn mentions(&self, ids: &[u64]) -> bool {
        self.messages.values().any(|mid| ids.contains(mid))
    }

    /// 删掉、改掉的那几条不再拿去整理，同一批里别的发言留着。
    pub fn withdraw(&mut self, ids: &[u64]) {
        let gone = self
            .messages
            .iter()
            .filter(|(_, mid)| ids.contains(mid))
            .map(|(&sid, _)| sid)
            .collect::<Vec<_>>();
        if gone.is_empty() {
            return;
        }
        let mut dropping = false;
        self.lines.retain(|line| {
            if let Some(n) = sid(line) {
                dropping = gone.contains(&n);
            } else if !line.starts_with("  ") {
                dropping = false;
            }
            !dropping
        });
        self.sids.retain(|n| !gone.contains(n));
        for n in &gone {
            self.authors.remove(n);
            self.messages.remove(n);
        }
    }

    pub fn heard(&self) -> Vec<String> {
        let mut out = Vec::<String>::new();
        let mut member = false;
        for line in &self.lines {
            if sid(line).is_some() {
                out.push(line.clone());
                member = true;
            } else if member && line.starts_with("  ") {
                let last = out.last_mut().unwrap();
                last.push('\n');
                last.push_str(line);
            } else {
                member = false;
            }
        }
        out
    }
}

fn chunks(run: Vec<&Turn>, source: Source, max: usize) -> Vec<Chunk> {
    let limit = max.max(2000);
    let mut out = Vec::<Chunk>::new();
    let mut used = 0;
    for t in run {
        let member = t.role == "user";
        let lines = if member {
            review_text(&t.content)
        } else {
            review_bot_lines(&t.content, &source.info.bot_name)
        };
        let mut kept = Vec::new();
        let mut cost = 0;
        for mut line in lines {
            if line.chars().count() > limit / 4 {
                line = line.chars().take(limit / 4).chain(['…']).collect();
            }
            let n = line.chars().count() + 1;
            if cost + n > limit {
                kept.push("（后面略）".to_owned());
                break;
            }
            cost += n;
            kept.push(line);
        }
        if out.is_empty() || used + cost > limit {
            out.push(Chunk {
                source: source.clone(),
                start: t.created_at,
                ids: Vec::new(),
                lines: Vec::new(),
                sids: Vec::new(),
                authors: BTreeMap::new(),
                messages: BTreeMap::new(),
            });
            used = 0;
        }
        let part = out.last_mut().unwrap();
        part.ids.push(t.id);
        // 模型回复、被截掉的尾部和文件正文都不能借伪造的编号指定改卡的人。
        if member {
            for n in kept.iter().filter_map(|s| sid(s)) {
                if !part.sids.contains(&n) {
                    part.sids.push(n);
                }
            }
        }
        part.lines.extend(kept);
        used += cost;
    }
    out
}

impl Engine<'_> {
    /// 重启后，连通组里尚未发言的另一个频道可能只恢复了位置。
    pub(super) fn review_room(&self, id: u64) -> Option<Room> {
        if let Some(st) = self.channels.get(&id) {
            return Some(st.room);
        }
        let (place, _) = self.places.get(&id)?;
        (!place.dm).then(|| Room::from_place(id, place))
    }

    /// 这里聊的平时会不会整理进人设卡、长期记忆。
    pub(in crate::engine) fn review_access_at(&self, room: Room) -> (bool, bool) {
        let access = self.review_access(room);
        (access.cards, access.memory)
    }

    pub(super) fn review_access(&self, room: Room) -> Access {
        let place = self.places.get(&room.id).map(|(p, _)| p);
        let enabled = |key| {
            self.settings
                .get(key, room.context())
                .and_then(|v| v.as_bool())
                == Some(true)
        };
        let public_or_explicit = |key: &str| {
            if room.dm.is_some() {
                return true;
            }
            let Some(p) = place.filter(|p| p.guild_id == room.guild && !p.dm) else {
                return false;
            };
            if p.public && !p.private_thread {
                return true;
            }
            let explicit = |channel| {
                self.settings
                    .overrides(Scope::Channel(channel))
                    .get(key)
                    .and_then(Value::as_bool)
            };
            explicit(room.id)
                .or_else(|| p.parent_id.filter(|_| !p.private_thread).and_then(explicit))
                .unwrap_or(false)
        };
        Access {
            cards: self.cards.is_some() && enabled("cards") && public_or_explicit("cards"),
            memory: self.memory.is_some()
                && enabled("long_memory")
                && public_or_explicit("long_memory"),
            private: self.memory.is_some() && room.dm.is_some() && enabled("dm_memory"),
        }
    }

    pub(super) fn review_plan(
        &self,
        conv: &Conversation,
        upto: i64,
        room: Room,
        info: &ChannelInfo,
    ) -> Result<(Vec<Chunk>, Vec<i64>)> {
        let key = conv.channel_id;
        let done = self.store.reviewed_turns(key, conv.reviewed_upto)?;
        let joined = if key < 0 {
            self.store.sync_joined_turns(key)?
        } else {
            BTreeMap::new()
        };
        let mut runs: Vec<(u64, Vec<&Turn>)> = Vec::new();
        let mut skip = Vec::new();
        for t in &conv.turns {
            if t.id <= conv.reviewed_upto || t.id > upto || done.contains(&t.id) {
                continue;
            }
            let id = t.origin.unwrap_or(key);
            if id <= 0
                || (key < 0 && joined.get(&id).is_none_or(|since| t.id <= *since))
                || (key > 0 && id != key)
            {
                skip.push(t.id);
                continue;
            }
            if let Some((_, run)) = runs.iter_mut().find(|(channel, _)| *channel == id as u64) {
                run.push(t);
            } else {
                runs.push((id as u64, vec![t]));
            }
        }
        let mut out = Vec::new();
        let messages = if runs.is_empty() {
            BTreeMap::new()
        } else {
            self.store.load_msgmap(key)?
        };
        for (id, run) in runs {
            let Some(src) = self.review_room(id) else {
                // 没恢复该频道的元数据时不能用别的频道的权限或预算。
                continue;
            };
            let access = self.review_access(src);
            if !access.any() || !self.allowed(src)? {
                skip.extend(run.iter().map(|t| t.id));
                continue;
            }
            let mut here = info.clone();
            if id != room.id {
                here.guild_name = self
                    .guild_names
                    .get(&(src.guild as i64))
                    .cloned()
                    .unwrap_or_else(|| src.guild.to_string());
                here.dm_user = None;
            }
            let source = Source {
                room: src,
                access,
                info: here,
                joined: joined.get(&(id as i64)).copied(),
            };
            for mut chunk in chunks(run, source, self.cfg.engine.review_max_chars) {
                if chunk.sids.is_empty() {
                    skip.extend(chunk.ids);
                    continue;
                }
                chunk.authors = self.store.load_authors(key, &chunk.sids)?;
                chunk.messages = chunk
                    .sids
                    .iter()
                    .filter_map(|n| Some((*n, u64::try_from(*messages.get(n)?).ok()?)))
                    .collect();
                if key < 0 {
                    let origins = self.store.msg_origins(key, &chunk.sids)?;
                    chunk
                        .authors
                        .retain(|sid, _| origins.get(sid) == Some(&(id as i64)));
                }
                out.push(chunk);
            }
        }
        Ok((out, skip))
    }

    pub(super) fn advance(&self, key: i64, guild: i64, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.store.mark_reviewed(ids)?;
        // 共用记录可交错排列。只吃掉连续完成的前缀，预算不足的服务器仍可在下次重试。
        let mut conv = self.store.load_conversation(key, guild)?;
        let done = self.store.reviewed_turns(key, conv.reviewed_upto)?;
        let upto = conv
            .turns
            .iter()
            .filter(|t| t.id > conv.reviewed_upto)
            .take_while(|t| done.contains(&t.id))
            .last()
            .map(|t| t.id);
        if let Some(id) = upto {
            self.store.set_reviewed(&mut conv, id)?;
        }
        Ok(())
    }
}
