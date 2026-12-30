//! 构造一个频道的一次请求。等待响应时不持有数据库事务或引擎的可变借用。
use super::{
    Engine, Outbox, Request, Step,
    budget::{Call, Limits},
    channel::{Callers, Lease, Room, same_home, sql_id},
    memory::{self, MemoryRound},
    privacy::Quote,
    proactive::{Mode, Policy},
    sharing::Shared,
    sync::SyncContext,
};
use crate::{
    actions::{Action, MusicOp, ReminderOp},
    config::AppConfig,
    llm::{RequestOptions, Thinking, build_messages},
    models::{ChannelInfo, ChatMessage, Completion, IncomingMessage, Role},
    prompts::{DM_PROMPT_MAX_CHARS, SystemPrompt},
    render::{RoundOptions, neutralize, neutralize_record, render_round},
    store::{Store, chat::Conversation},
    textutil::one_line,
};
use rusqlite::{Error, Result};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

const OUTPUT_CAP: usize = 8000;

pub(super) struct Round {
    pub tools: super::tools::RoundTools,
    pub lease: Lease,
    pub mode: Mode,
    /// 正跟着这里的聊天，没人 @ 它。
    pub following: bool,
    pub conv: Conversation,
    pub numbered: Vec<(i32, IncomingMessage)>,
    pub targets: Vec<i32>,
    pub messages: BTreeMap<i64, i64>,
    /// 更早的几条是谁说的。只查动作里写到的。
    pub older: BTreeMap<i32, u64>,
    pub stickers: Vec<String>,
    /// 这里能用的服务器表情，没列给它看的也在。
    pub emojis: Vec<String>,
    pub notes: Vec<i64>,
    pub reminder_notes: usize,
    pub edits: Vec<(u64, String)>,
    pub reactions: super::reactions::Told,
    pub started: f64,
    pub owner: bool,
    pub retried: bool,
    pub sync: SyncContext,
    pub memory: MemoryRound,
    pub shared: Shared,
    pub bot_name: String,
    /// 照念了人设卡、正在让它重说：原来的动作，和那次请求的记账行。
    pub rewrite: Option<(Vec<Action>, i64)>,
    /// 先去办的每一步：问了什么、它要办什么。最后和回话一起写进记录。
    pub steps: Vec<(Value, String)>,
    /// 最近一步实际去办的动作。写进记录的那份不含操作电脑的内容。
    pub wanted: Vec<Action>,
    /// 看完主人指的文件以后，还能照着改一次人设。
    pub persona_next: bool,
    /// 已经问过模型，或者读过资料、花过钱。
    pub begun: bool,
    /// 这一轮已经花了多少，写进日志。
    pub spent: f64,
    pub thinking: Thinking,
}

impl Round {
    pub(super) fn source_current(&self, id: u64) -> bool {
        self.lease.batch.current(id)
    }

    /// 这一批里别人说的话。
    fn people(&self) -> impl DoubleEndedIterator<Item = &(i32, IncomingMessage)> {
        self.numbered.iter().filter(|(_, m)| !m.is_bot)
    }

    /// to 写的是谁的话。写的是更早的消息，就看那个人这次有没有说话。认不出的编号当成没写。
    fn named<'m>(
        &'m self,
        to: Option<i32>,
        otherwise: Option<&'m IncomingMessage>,
    ) -> Option<&'m IncomingMessage> {
        let Some(sid) = to else {
            return otherwise;
        };
        let here = self.people().find(|(n, _)| *n == sid);
        match (here, self.older.get(&sid)) {
            (Some((_, m)), _) => Some(m),
            (None, Some(&uid)) => {
                let mut theirs = self.people().filter(|(_, m)| m.author_id == uid);
                theirs.next_back().map(|(_, m)| m)
            }
            (None, None) => otherwise,
        }
    }

    /// 按模型看到的点名确定是谁要办的。没写、写错了就是最后叫它的人。
    /// 那个人没 @ 它、是接着聊的时候让它办事的，就只办他自己那件：写明是旁人的，照旁人自己的身份来。
    fn asker(&self, to: Option<i32>) -> Option<&IncomingMessage> {
        let called = |sid: i32| {
            let mut found = self.people().filter(|(n, m)| *n == sid && m.trigger);
            found.next().map(|(_, m)| m)
        };
        if let Some(sid) = to.filter(|n| self.targets.contains(n)) {
            return called(sid);
        }
        let last = called(*self.targets.last()?)?;
        if from_chat(last) {
            self.named(to, Some(last))
        } else {
            Some(last)
        }
    }

    /// 替谁点歌。停歌、切歌要看他在不在那个语音频道里：接着聊的时候让它办的，旁边还有别人说话，就要写明是谁。
    pub(super) fn listener(&self, to: Option<i32>, op: &MusicOp) -> Option<&IncomingMessage> {
        let m = self.caller(to)?;
        let sure = to.is_some()
            || !from_chat(m)
            || matches!(op, MusicOp::Play(_) | MusicOp::Queue)
            || same_person(self.people().map(|(_, m)| m)).is_some();
        sure.then_some(m)
    }

    /// 接着聊的时候让它办的那一轮里，写了旁人更早要的提醒，这次又没有他的话。
    pub(super) fn lost_reminder(&self, actions: &[Action]) -> bool {
        self.asked_mid_chat()
            && actions
                .iter()
                .any(|a| matches!(a, Action::Remind { to, .. } if self.asker(*to).is_none()))
    }

    /// 核对过是谁要的提醒：编号换成他那条的。没真的叫它的人只能设新的，另外列出来。
    pub(super) fn reminders(&self, actions: &mut [Action]) -> (Vec<i32>, Vec<i32>) {
        let mut askers = Vec::new();
        for a in actions {
            if let Action::Remind { to, .. } = a
                && let Some(m) = self.caller(*to)
                && let Some((sid, _)) = self.people().find(|(_, x)| x.message_id == m.message_id)
            {
                *to = Some(*sid);
                askers.push(*sid);
            }
        }
        askers.extend(&self.targets);
        let chat = self.people().filter(|(_, m)| from_chat(m));
        (askers, chat.map(|(n, _)| *n).collect())
    }

    /// 先确定发起人，再检查原话。不能转由同轮的其他人授权。
    pub(super) fn caller(&self, to: Option<i32>) -> Option<&IncomingMessage> {
        self.asker(to).filter(|m| self.source_current(m.message_id))
    }

    /// 等模型的时候，要它办事的那句话被改了。照旧话办不对，不办又和回话里说的对不上，
    /// 只能拿改过的内容重新问。删掉的不用问，那件事不办就是了。
    pub(super) fn outdated<'b>(&self, mut ops: impl Iterator<Item = &'b Action>) -> bool {
        let batch = &self.lease.batch;
        let edited = |m: &IncomingMessage| batch.edited(m.message_id);
        ops.any(|op| match op {
            Action::Remind { to, .. }
            | Action::Music { to, .. }
            | Action::Desktop { to, .. }
            | Action::Persona { to, .. } => self.asker(*to).is_some_and(edited),
            Action::Card { to, .. } => {
                self.targets.contains(to) && self.asker(Some(*to)).is_some_and(edited)
            }
            // 记忆没写是谁要记的，叫它的几条里有一条变了，就分不清还该不该记。
            Action::Memory(_) | Action::DmMemory(_) => {
                let mut calls = self.numbered.iter().filter(|(_, m)| m.trigger);
                calls.clone().any(|(_, m)| !batch.current(m.message_id))
                    && calls.any(|(_, m)| !batch.gone(m.message_id))
            }
            _ => false,
        })
    }

    /// 要说的话、要办的事里用到了别的频道刚删掉的消息。没用到的照常说、照常办。
    pub(super) fn leaks<'b>(&self, actions: impl IntoIterator<Item = &'b Action>) -> bool {
        self.lease.withdrawn().next().is_some()
            && actions
                .into_iter()
                .flat_map(Action::texts)
                .any(|text| self.lease.leaks(text))
    }

    /// 正跟着聊的那一轮里，它写了别人让它办、要被叫到才能办的动作：返回是哪几句话让它办的。
    /// 只有点歌、设提醒、记长期记忆和看文件算。改人设、改人设卡、取消提醒、操作电脑要明确叫它。
    /// 上网搜、找图、打开链接另有自己的开关，查卡和翻记录是它自己想查，也不算。
    /// 分不清是谁要的就不办：放歌、提醒都照这个人的身份来，不能算到旁人头上。
    pub(super) fn asked(&self, actions: &[Action]) -> Vec<u64> {
        if !self.following || !self.steps.is_empty() {
            return Vec::new();
        }
        let speaker = same_person(self.people().map(|(_, m)| m));
        // 没写是谁要的：看它这次在回谁。只有一个人在说话就是他。
        let answered = actions.iter().filter_map(|a| match a {
            Action::Reply { target, .. } => self.named(target.to, None),
            _ => None,
        });
        let likely = same_person(answered).or(speaker);
        let file = |sid: i32| {
            let mid = self.messages.get(&sid.into());
            mid.is_some_and(|&mid| self.tools.has_file(mid as u64))
        };
        let mut out = Vec::new();
        for a in actions {
            let who = match a {
                Action::Music {
                    to,
                    op: MusicOp::Play(_) | MusicOp::Queue,
                } => self.named(*to, likely),
                // 停歌、切歌要看他在不在那个语音频道里。它在回谁，不等于是谁要停。
                Action::Music { to, .. } => self.named(*to, speaker),
                Action::Remind {
                    to,
                    op: ReminderOp::Add { .. },
                } => self.named(*to, likely),
                Action::Memory(_) => likely,
                // to 是带文件的那条，不一定是他说的。
                Action::Read { to } if file(*to) => likely.or_else(|| self.named(Some(*to), None)),
                _ => continue,
            };
            // 撤回了的不办。@ 过它的、已经按叫了它办过的，没办成也不再来一次。
            if let Some(m) = who
                && from_chat(m)
                && !m.asked
                && !self.lease.batch.gone(m.message_id)
                && !out.contains(&m.message_id)
            {
                out.push(m.message_id);
            }
        }
        out
    }

    /// 没人叫它的时候，写了办不了的事。话里多半说办了，其实没有。
    /// 记东西不算：没人叫它时说过的话，定期整理也会记下来。
    pub(super) fn beyond(&self, actions: &[Action]) -> bool {
        self.mode != Mode::Mention
            && actions.iter().any(|a| {
                matches!(
                    a,
                    Action::Music { .. }
                        | Action::Remind { .. }
                        | Action::Persona { .. }
                        | Action::Desktop { .. }
                )
            })
    }

    /// 有人没 @ 它、接着聊的时候让它办事，按叫了它重来的这一轮。
    pub(super) fn asked_mid_chat(&self) -> bool {
        self.numbered.iter().any(|(_, m)| m.trigger && m.asked)
    }

    /// 动作里写到、又不在这一批里的编号。
    pub(super) fn unknown(&self, actions: &[Action]) -> Vec<i64> {
        let to = actions.iter().filter_map(|a| match a {
            Action::Music { to, .. } | Action::Remind { to, .. } => *to,
            Action::Reply { target, .. } => target.to,
            Action::Read { to } => Some(*to),
            _ => None,
        });
        let here = |sid: &i32| self.numbered.iter().any(|(n, _)| n == sid);
        to.filter(|sid| !here(sid)).map(i64::from).collect()
    }

    /// 叫它的那几条，按先后。
    pub fn calls(&self) -> Vec<u64> {
        let calls = self.numbered.iter().filter(|(_, m)| m.trigger);
        calls.map(|(_, m)| m.message_id).collect()
    }
    pub fn callers(&self) -> Callers {
        Callers {
            ids: self.calls(),
            handled: Rc::clone(&self.lease.batch.handled),
        }
    }

    /// 第一次问之前，重做没有代价。问过、办过事以后，别处的变化不再打断它。
    pub(super) fn guard(&self) -> super::DispatchGuard {
        if self.begun {
            self.lease.guard()
        } else {
            self.lease.draft_guard()
        }
    }

    pub fn kind(&self) -> &'static str {
        if self.mode == Mode::Mention {
            "mention"
        } else {
            "proactive"
        }
    }
    pub fn options(&self, cfg: &AppConfig, thinking: Thinking) -> RequestOptions {
        let ec = &cfg.engine;
        let plain = |t| RequestOptions::for_chat(self.lease.room.guild, t, ec);
        let mut options = plain(thinking);
        // 主人叫它时可能要整段重写人设，多留一些。
        let owned = |n: usize| n.saturating_add(4000).min(OUTPUT_CAP);
        if self.owner {
            options.max_tokens = options.max_tokens.map(owned);
        }
        if self.retried {
            // 重试时不思考，上限取两种里大的那个：长回复（最多 5 条 × 2000 字）被截断了，这次放得下。
            let mut room = ec.max_output_tokens.max(ec.max_thinking_tokens);
            if self.owner {
                room = room.max(plain(self.thinking).max_tokens.map_or(0, owned));
            }
            options.max_tokens = Some(room.min(OUTPUT_CAP));
        }
        options
    }
}

/// 没 @ 它，也不是私信：接着聊的时候说的。
fn from_chat(m: &IncomingMessage) -> bool {
    !m.addressed() && !m.private
}

/// 都是同一个人说的，就是他最后那句。
fn same_person<'m>(
    mut said: impl Iterator<Item = &'m IncomingMessage>,
) -> Option<&'m IncomingMessage> {
    let first = said.next()?;
    said.try_fold(first, |last, m| {
        (m.author_id == last.author_id).then_some(m)
    })
}

fn prompt(
    store: &Store,
    cfg: &AppConfig,
    room: Room,
    info: &ChannelInfo,
    view: &crate::settings::View<'_, &Store>,
    summary: Option<String>,
) -> Result<SystemPrompt> {
    let ec = &cfg.engine;
    let (dm_with, dm_prompt) = if let Some(uid) = room.dm {
        let name = neutralize(&one_line(info.dm_with.as_deref().unwrap_or("对方"), 32));
        let pref = store.dm_prompt(sql_id(uid)?, sql_id(room.guild)?)?;
        (
            Some(name),
            neutralize_record(&pref.chars().take(DM_PROMPT_MAX_CHARS).collect::<String>()),
        )
    } else {
        (None, String::new())
    };
    let stickers = info
        .stickers
        .iter()
        .take(ec.sticker_list_limit)
        .map(|s| neutralize(&one_line(s, 30)))
        .collect();
    Ok(SystemPrompt {
        name: neutralize(&one_line(&info.bot_name, 40)),
        channel: neutralize(&one_line(&info.channel_name, 60)),
        guild: neutralize(&one_line(&info.guild_name, 60)),
        persona: view
            .get("persona")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        summary,
        dm_with,
        dm_prompt,
        emojis: info
            .emojis
            .iter()
            .take(ec.emoji_list_limit)
            .cloned()
            .collect(),
        more_emojis: info.emojis.len().saturating_sub(ec.emoji_list_limit),
        stickers,
        more_stickers: info.stickers.len().saturating_sub(ec.sticker_list_limit),
        memory_max: ec.memory_max_entries,
        entry_max: ec.memory_entry_chars,
        card_max: ec.card_max_chars,
        dm_memory_max: ec.dm_memory_max_entries,
        dm_entry_max: ec.dm_memory_entry_chars,
        remind: view.get("reminders").and_then(Value::as_bool) == Some(true),
        ..Default::default()
    })
}

impl<'a> Engine<'a> {
    pub(super) fn memory_env<'b>(
        &'b self,
        room: Room,
        sync: &SyncContext,
        view: &'b crate::settings::View<'_, &Store>,
        at: f64,
    ) -> memory::Env<'b> {
        memory::Env {
            store: self.store,
            cards: self.cards,
            memory: self.memory,
            cfg: self.cfg,
            view,
            guild: room.guild as i64,
            channel: room.id as i64,
            dm: room.dm.map(|uid| uid as i64),
            synced: sync.origin.is_some(),
            foreign: sync.foreign,
            guild_names: &self.guild_names,
            now: at,
        }
    }

    /// 每次收到消息或 tick 时可调用。未到时间、同频道仍在处理或没有新消息时不预留模型费用。
    pub fn start(&mut self, channel: u64, info: &ChannelInfo, at: f64) -> Result<Step<'a>> {
        let Some(room) = self.channels.get(&channel).map(|st| st.room) else {
            return Ok(Step::Idle);
        };
        if !self.allowed(room)?
            || !same_home(self.store, room)?
            || (info.dm_user.is_some() && info.dm_user != room.dm)
        {
            self.shut(channel)?;
            return Ok(Step::Idle);
        }
        let cid = sql_id(channel)?;
        let gid = sql_id(room.guild)?;
        self.refresh_privacy(at)?;
        let access = self.access(room)?;
        if self.maintenance.busy(access.key)
            || access.key < 0
                && self.store.sync_members(access.key)?.iter().any(|&id| {
                    self.channels
                        .get(&(id as u64))
                        .is_some_and(|st| st.busy.strong_count() > 0)
                })
        {
            return Ok(Step::Idle);
        }
        if !info.guild_name.is_empty() {
            self.guild_names
                .entry(gid)
                .or_insert_with(|| info.guild_name.clone());
        }
        let private = room.dm.is_some();
        let ec = &self.cfg.engine;
        let view = self.settings.view(room.context());
        let st = self.channels.get_mut(&channel).unwrap();
        if st.busy.strong_count() > 0 {
            return Ok(Step::Idle);
        }
        st.queue
            .prune(at - ec.pending_max_age_seconds, ec.max_pending_messages);
        st.reactions.prune(at - ec.pending_max_age_seconds);
        let policy = Policy::new(self.store, self.cfg, &view, cid, private)?;
        let mode = if st.queue.messages.iter().any(|m| m.trigger) {
            if let Some(until) = st.queue.wait_until(private, st.typing).filter(|&t| t > at) {
                return Ok(Step::WaitUntil(until));
            }
            Mode::Mention
        } else {
            if at < st.error_until || at < self.paused_until {
                return Ok(Step::Idle);
            }
            let Some(mode) = st
                .schedule
                .ready(&policy, &st.queue.messages, at, (self.roll)())?
            else {
                return Ok(Step::Idle);
            };
            mode
        };
        let limits = Limits::from_settings(&self.settings, room.context())?;
        let (over, hard) = self.budget.over(gid, limits, at)?;
        let owner = st.queue.messages.iter().any(|m| m.from_owner && m.trigger);
        if hard
            || at < self.paused_until
            || (mode != Mode::Mention && over)
            || (private && !owner && (over || self.budget.dm_over(cid, limits, at)?))
        {
            let lease = st.reserve(access);
            let targets = st.queue.take_triggers(&lease.batch.ids);
            let hard = hard || at < self.paused_until;
            return self.blocked(lease, mode, owner, targets, at, hard);
        }

        let mut sync = self.sync_context(room)?;
        if sync.origin.is_some() {
            if mode == Mode::Mention {
                self.absorb_others(channel, at)?;
            }
            self.past_digest(&mut sync, &info.bot_name)?;
        }
        let view = self.settings.view(room.context());
        let policy = Policy::new(self.store, self.cfg, &view, cid, private)?;
        let st = &self.channels[&channel];
        let mut conv = self.store.load_conversation(sync.key, sync.guild)?;
        let mut messages = self.store.load_msgmap(sync.key)?;
        let mut remote = BTreeMap::new();
        if let Some(origin) = sync.origin {
            let origins = self.store.load_msg_origins(sync.key)?;
            // 其他频道的短编号只用于追踪撤回，不能被本频道用来引用或提醒。
            messages.retain(|&sid, &mut mid| match origins.get(&sid) {
                Some(&source) if source == origin => true,
                Some(&source) => {
                    remote.insert(sid, (source as u64, mid as u64));
                    false
                }
                None => false,
            });
        }
        let batch = &st.queue.messages;
        let skip = batch.len().saturating_sub(ec.max_batch_messages.max(1));
        let mut numbered = Vec::new();
        let mut targets = Vec::new();
        for (i, m) in batch.iter().enumerate() {
            if i < skip && !m.trigger {
                continue;
            }
            let sid = i32::try_from(conv.next_short_id).map_err(|_| Error::InvalidQuery)?;
            if m.trigger {
                targets.push(sid);
            }
            numbered.push((sid, m.clone()));
            messages.insert(conv.next_short_id, sql_id(m.message_id)?);
            conv.next_short_id += 1;
        }
        self.store
            .note_emojis(numbered.iter_mut().flat_map(|(_, m)| &mut m.emojis))?;
        let sid_by_msg = messages
            .iter()
            .filter_map(|(&sid, &mid)| Some((mid.try_into().ok()?, sid.try_into().ok()?)))
            .collect::<HashMap<u64, i32>>();
        let mut reacted = st.reactions.shown(&sid_by_msg, |sid| {
            numbered.iter().any(|(n, _)| *n == sid) || super::reactions::visible(&conv, sid)
        });
        self.store
            .note_emojis(reacted.iter_mut().map(|r| &mut r.emoji))?;
        let notes = self.store.channel_notes(cid)?;
        let mut context = self
            .reminders
            .notes_for(cid, gid, room.dm.map(sql_id).transpose()?);
        let reminder_notes = context.len();
        context.extend(notes.iter().map(|(_, note)| note.clone()));
        context.extend(st.edit_notes.values().map(|n| n.text.clone()));
        let mut shared = if mode == Mode::Mention && !sync.foreign {
            self.shared_context(st, &sync, &numbered, at)?
        } else {
            Shared::default()
        };
        shared.append_to(&mut context);
        let mut system = prompt(
            self.store,
            self.cfg,
            room,
            info,
            &view,
            conv.summary.clone(),
        )?;
        system.share =
            !sync.foreign && view.get("share_memory").and_then(Value::as_bool) == Some(true);
        if sync.origin.is_some() {
            system.sync = Some(sync.others.clone());
            system.sync_here = sync.here.clone();
            system.sync_past = sync.past.clone();
            system.sync_foreign = sync.foreign;
            system.sync_cards = self.cards.map(|c| c.shared()).transpose()?.unwrap_or(true)
                || view.get("cards").and_then(Value::as_bool) != Some(true);
        }
        let memory = memory::prepare(
            self.memory_env(room, &sync, &view, at),
            &st.shown,
            &conv,
            info,
            &numbered,
            &mut system,
        )?;
        context.extend(memory.context.iter().cloned());
        let following = mode == Mode::Proactive && st.schedule.following;
        let mut tools =
            super::tools::RoundTools::prepare(self, st, &view, &mut system, &conv, mode, at);
        let mut listed = super::tools::Listed::load(self.store, info, ec.emoji_list_limit)?;
        // 私信里看图算对方的额度，不花在没人用的表情上。
        if room.dm.is_none() && !over {
            tools.listed = std::mem::take(&mut listed.unknown);
        }
        if room.dm.is_some() && info.dm_user != room.dm {
            system.desktop = None;
            tools.disable_desktop();
        }
        if system.music && mode == Mode::Mention {
            let playing = self
                .tools
                .as_ref()
                .and_then(|f| f.voice.as_ref())
                .and_then(|v| v.status(room.guild));
            let previous = crate::render::previous_music(
                conv.turns
                    .iter()
                    .rev()
                    .filter(|t| t.role == "user" && (!sync.foreign || t.origin == Some(cid)))
                    .map(|t| &t.content),
            );
            let prefix = if sync.foreign {
                format!("「{}」的", self.server_label(gid))
            } else {
                String::new()
            };
            let current =
                playing.map(|s| format!("（现在{prefix}{}）", neutralize(&one_line(&s, 300))));
            if current != previous {
                context
                    .push(current.unwrap_or_else(|| format!("（现在{prefix}语音频道没在放歌。）")));
            }
        }
        let news =
            mode == Mode::Bubble && tools.search && policy.wants_news(gid, at, (self.roll)())?;
        let render = RoundOptions {
            kind: if mode == Mode::Mention {
                "mention"
            } else {
                "proactive"
            }
            .into(),
            targets: targets.clone(),
            now: at,
            tz: self.cfg.bot.timezone.clone(),
            max_chars: ec.max_chars_per_message,
            sid_by_msg,
            context,
            cards: memory.cards.clone(),
            reactions: reacted,
            where_: sync.here.clone(),
            omitted: st.queue.omitted + batch.len() - numbered.len(),
            following,
            fresh_since: (mode != Mode::Mention && !following)
                .then_some(at - super::proactive::FRESH_SECONDS),
            hint: (mode == Mode::Bubble)
                .then(|| st.schedule.greeting(&policy, info.dm_with.as_deref(), at)),
            ..Default::default()
        };
        let content = render_round(&numbered, &render).map_err(|_| Error::InvalidQuery)?;
        let reactions = st.reactions.told();
        let st = self.channels.get_mut(&channel).unwrap();
        let discover = if news && st.schedule.needs_topics(&policy)? {
            st.schedule
                .scout_prompt(&policy, &conv, &info.bot_name, &st.queue.messages, at)?
        } else {
            None
        };
        let (system, bare) = st.palette.write(system, listed);
        tools.bare = bare;
        let references = self.store.turn_sources(sync.key)?;
        let history = std::mem::take(&mut conv.turns)
            .into_iter()
            .map(|t| {
                let role = match t.role.as_str() {
                    "user" => Role::User,
                    "assistant" => Role::Assistant,
                    _ => return Err(Error::InvalidQuery),
                };
                if let Some(parts) = references.get(&t.id) {
                    shared.quotes.extend(self.sources.restore(
                        parts,
                        &t.content,
                        role == Role::Assistant,
                    ));
                }
                Ok(ChatMessage::new(role, t.content))
            })
            .collect::<Result<Vec<_>>>()?;
        if !remote.is_empty() {
            // msgmap 还保留了压缩以前的编号。只登记实际进入这次请求的异地消息。
            for (sid, line) in crate::render::numbered_history(&history, &info.bot_name) {
                if let Some(&(source, mid)) = sid.and_then(|n| remote.get(&n)) {
                    let kept = self.sources.watch_message(source, mid);
                    shared.quotes.push(Quote::new((source, mid), kept, &line));
                }
            }
        }
        let input = build_messages(system, history, content);
        let key = if mode == Mode::Mention {
            "mention_thinking"
        } else {
            "proactive_thinking"
        };
        let thinking = match view.get(key).and_then(Value::as_str) {
            Some("low") => Thinking::Low,
            Some("high") => Thinking::High,
            _ => Thinking::Off,
        };
        let mut lease = st.reserve(access);
        lease.sources = std::mem::take(&mut shared.sources);
        lease.people = memory
            .quoted()
            .map(|(user, texts)| (self.sources.watch_person(user), texts))
            .chain(std::mem::take(&mut shared.people))
            .collect();
        lease.quotes = Rc::new(std::mem::take(&mut shared.quotes));
        lease.asked = numbered
            .iter()
            .filter(|(_, m)| m.trigger && !m.is_bot)
            .map(|(_, m)| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\0");
        let restarts = st.restarts;
        if restarts > 0 && mode != Mode::Mention {
            st.restarts = 0;
        }
        let round = Round {
            tools,
            lease,
            sync,
            memory,
            shared,
            bot_name: info.bot_name.clone(),
            rewrite: None,
            steps: Vec::new(),
            wanted: Vec::new(),
            persona_next: false,
            begun: false,
            spent: 0.,
            thinking,
            mode,
            following,
            conv,
            numbered,
            targets,
            messages,
            older: BTreeMap::new(),
            owner,
            stickers: info.stickers.clone(),
            emojis: info.emojis.clone(),
            started: at,
            retried: false,
            notes: notes.into_iter().map(|(id, _)| id).collect(),
            reminder_notes,
            reactions,
            edits: st
                .edit_notes
                .iter()
                .map(|(&mid, n)| (mid, n.text.clone()))
                .collect(),
        };
        if news {
            return self.start_news(
                round,
                super::tools::Discovery {
                    input,
                    render,
                    dm_with: info.dm_with.clone(),
                },
                discover,
                at,
            );
        }
        self.prepare_tools(round, input, render, None, None, at)
    }

    pub(super) fn request(
        &mut self,
        round: Round,
        input: Vec<ChatMessage>,
        thinking: Thinking,
        at: f64,
    ) -> Result<Step<'a>> {
        let options = round.options(self.cfg, thinking);
        let room = round.lease.room;
        let limits = Limits::from_settings(&self.settings, room.context())?;
        let call = Call {
            guild_id: sql_id(room.guild)?,
            channel_id: sql_id(room.id)?,
            kind: round.kind(),
            private: room.dm.is_some(),
            owner: round.owner,
            hard: None,
        };
        let Some(hold) = self
            .budget
            .reserve(call, limits, &input, options.max_tokens, at)?
        else {
            return self.refused(round, input, at);
        };
        Ok(Step::Request(Box::new(Request {
            model: &self.cfg.deepseek.model,
            round,
            hold,
            input,
            options,
        })))
    }

    /// 剩下的额度不够再问一次。已经有的结果照样用：重说没成就只办事，查过的、点过的记下来。
    fn refused(
        &mut self,
        mut round: Round,
        mut input: Vec<ChatMessage>,
        at: f64,
    ) -> Result<Step<'a>> {
        if let Some((first, row)) = &round.rewrite
            && !round.leaks(first)
        {
            let row = *row;
            input.truncate(input.len().saturating_sub(2));
            return self.close(round, input, Completion::default(), row, at);
        }
        let st = self.channels.get_mut(&round.lease.room.id).unwrap();
        let targets = st.queue.take_triggers(&round.lease.batch.ids);
        self.leave_trace(&mut round, &input, false, at)?;
        self.blocked(round.lease, round.mode, round.owner, targets, at, false)
    }

    fn blocked(
        &mut self,
        lease: Lease,
        mode: Mode,
        owner: bool,
        targets: Vec<u64>,
        at: f64,
        hard: bool,
    ) -> Result<Step<'a>> {
        let room = lease.room;
        let view = self.settings.view(room.context());
        let policy = Policy::new(
            self.store,
            self.cfg,
            &view,
            sql_id(room.id)?,
            room.dm.is_some(),
        )?;
        let st = self.channels.get_mut(&room.id).unwrap();
        st.schedule.defer(&policy, mode, at, (self.roll)());
        st.decision = if at < self.paused_until {
            "DeepSeek 暂停中"
        } else {
            "剩余额度不足以发起这次请求"
        }
        .into();
        if targets.is_empty() {
            return Ok(Step::Idle);
        }
        let mut out = Outbox::new(lease, mode);
        if room.dm.is_some() && !owner && !hard {
            let day = self.budget.day(at)?;
            let mid = *targets.last().unwrap();
            if st.notice_day.as_ref() != Some(&day) {
                st.notice_day = Some(day);
                out.notice(mid);
            } else {
                out.react(mid, "💤");
            }
        } else {
            for mid in targets {
                out.react(mid, "⚠️");
            }
        }
        Ok(Step::Send(out))
    }
}
