//! 对话引擎。接收消息、调用工具、发起请求、提交响应和实际发送可分别驱动。

pub mod budget;
pub mod compact;
pub mod memory;
pub mod proactive;
pub mod reminders;
pub mod sync;
pub mod tools;

mod channel;
mod delivery;
mod privacy;
mod round;
mod sharing;

use crate::{
    actions::{self, Action, Target},
    config::AppConfig,
    llm::{self, RequestOptions, Thinking},
    models::{ChannelPlace, ChatMessage, Completion, Role, Usage},
    quota::SlidingWindow,
    render::neutralize,
    settings::Settings,
    store::{CardStore, MemoryStore, Store, chat::Assignment},
    textutil::one_line,
};
use budget::{Budget, Reservation};
pub(crate) use channel::DispatchGuard;
use channel::{Channel, sql_id};
pub use delivery::{Outbox, Outgoing};
use proactive::{Mode, Policy};
use reminders::{ReminderRound, Reminders};
use round::Round;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// 结果因为撤回记忆、改设置而作废时，同一批点名最多重来几次。还不行就加个 ⚠️，不一直花钱。
const MAX_RESTARTS: u8 = 2;

/// 时钟和外部 I/O 都交给适配器。一个实例管理所有频道，共享同一份全局费用预留。
pub struct Engine<'a> {
    cfg: &'a AppConfig,
    store: &'a Store,
    pub(super) cards: Option<&'a CardStore>,
    pub(super) memory: Option<&'a MemoryStore>,
    pub(super) maintenance: compact::State,
    pub(super) places: HashMap<u64, (ChannelPlace, String)>,
    pub(super) guild_names: BTreeMap<i64, String>,
    sources: privacy::Sources,
    recent: sharing::Recent,
    checked_privacy: Option<privacy::Revision>,
    pub settings: Settings<&'a Store>,
    pub reminders: Reminders<'a>,
    budget: Budget<'a>,
    tools: Option<tools::Features>,
    owner: Option<u64>,
    channels: HashMap<u64, Channel>,
    limiter: SlidingWindow<(u64, u64)>,
    paused_until: f64,
    roll: fn() -> f64,
}

#[must_use]
pub enum Step<'a> {
    Idle,
    WaitUntil(f64),
    Tools(Box<tools::Task<'a>>),
    Request(Box<Request<'a>>),
    Send(Outbox),
}

/// 不可复制的请求。放弃尚未发出的请求会释放预留。已发出的请求须把结果交给 finish。
pub struct Request<'a> {
    model: &'a str,
    input: Vec<ChatMessage>,
    options: RequestOptions,
    round: Round,
    pub(crate) hold: Reservation<'a>,
}

impl Request<'_> {
    pub(crate) fn guard(&self) -> DispatchGuard {
        self.round.lease.guard()
    }
    pub fn payload(&self) -> llm::Payload<'_> {
        llm::build_payload(self.model, &self.input, &self.options)
    }
    pub fn channel(&self) -> u64 {
        self.round.lease.room.id
    }
    pub fn mode(&self) -> Mode {
        self.round.mode
    }
}

pub enum Failure {
    /// 账本写入失败，停止该次调用并向事件循环报告数据库错误。
    Ledger(Error),
    /// 请求可能已经计费，使用预留时估算的用量。
    Timeout,
    Rejected {
        status: Option<u16>,
        usage: Option<Usage>,
    },
    /// 调用方确认已计费时传回用量，未发出的调用只释放预留。
    Cancelled(Option<Usage>),
}

impl<'a> Engine<'a> {
    pub fn new(store: &'a Store, cfg: &'a AppConfig, owner: Option<u64>) -> Result<Self> {
        Ok(Self {
            cfg,
            store,
            owner,
            cards: None,
            memory: None,
            maintenance: compact::State::default(),
            places: HashMap::new(),
            guild_names: BTreeMap::new(),
            sources: Default::default(),
            recent: Default::default(),
            checked_privacy: None,
            channels: HashMap::new(),
            limiter: SlidingWindow::default(),
            settings: Settings::with_store(&cfg.defaults, store)
                .map_err(|_| Error::InvalidQuery)?,
            reminders: Reminders::new(store, cfg),
            budget: Budget::new(store, cfg)?,
            tools: None,
            paused_until: 0.,
            roll: rand::random::<f64>,
        })
    }

    /// 接入已有的两个独立库。启动时先完成三库的恢复及隐私清理。
    pub fn with_memory(
        mut self,
        cards: &'a CardStore,
        memory: &'a MemoryStore,
        at: f64,
    ) -> Result<Self> {
        self.store.recover_storage(cards, memory, self.cfg, at)?;
        self.cards = Some(cards);
        self.memory = Some(memory);
        self.checked_privacy = None;
        self.refresh_privacy(at)?;
        Ok(self)
    }

    /// 回放时可固定随机分位。生产使用默认随机源。
    pub fn with_roll(mut self, roll: fn() -> f64) -> Self {
        self.roll = roll;
        self
    }

    /// 先结清已经产生的费用，再验证当前频道状态，避免过期结果写回或发出。
    pub fn finish(
        &mut self,
        request: Box<Request<'a>>,
        result: std::result::Result<Completion, Failure>,
        at: f64,
    ) -> Result<Step<'a>> {
        let Request {
            mut round,
            hold,
            mut input,
            ..
        } = *request;
        if let Some(discovery) = round.tools.discovery.take() {
            let topics = match result {
                Ok(done) => {
                    hold.settle(done.usage, "topics", at)?;
                    Some(done.content)
                }
                Err(Failure::Timeout) => {
                    hold.timeout(at)?;
                    None
                }
                Err(Failure::Rejected { usage, .. }) => {
                    hold.fail(usage, at)?;
                    None
                }
                Err(Failure::Cancelled(usage)) => {
                    return self.failed(round, hold, Failure::Cancelled(usage), at);
                }
                Err(Failure::Ledger(err)) => return Err(err),
            };
            if !self.current(&round, at)? {
                return Ok(self.stopped(round));
            }
            return self.news(round, *discovery, topics, at);
        }
        let completion = match result {
            Ok(result) => result,
            Err(Failure::Rejected {
                status: Some(400 | 413 | 422),
                usage,
            }) if round.tools.can_retry(&input) => {
                hold.fail(usage, at)?;
                if !self.current(&round, at)? {
                    return Ok(self.stopped(round));
                }
                round.tools.without_images(&mut input);
                let thinking = round.thinking;
                return self.request(round, input, thinking, at);
            }
            Err(failure) => return self.failed(round, hold, failure, at),
        };
        let live = self.round_live(&round, at);
        let retry = matches!(live, Ok(true))
            && !round.retried
            && round.rewrite.is_none()
            && round.mode == Mode::Mention
            && (completion.content.trim().is_empty()
                || (completion.finish_reason.as_deref() == Some("length")
                    && !actions::parse_actions(&completion.content).1));
        let outcome = if !matches!(live, Ok(true)) {
            "discarded"
        } else if retry {
            "empty"
        } else {
            "pending"
        };
        let receipt = hold.settle(completion.usage, outcome, at);
        if receipt.is_err() || !matches!(live, Ok(true)) {
            let last = self.retire(&round, &live);
            receipt?;
            live?;
            return Ok(give_up(round, last));
        }
        let receipt = receipt?;
        if retry {
            round.retried = true;
            return self.request(round, input, Thinking::Off, at);
        }
        let (actions, raw) = interpret(&round, &completion);
        if round.rewrite.is_some() {
            input.truncate(input.len().saturating_sub(2));
        } else if round.mode == Mode::Mention && round.memory.recited(&actions) {
            self.store.set_outcome(receipt.row, "recited")?;
            round.rewrite = Some(actions);
            input.push(ChatMessage::new(
                Role::Assistant,
                Value::String(completion.content),
            ));
            input.push(ChatMessage::new(
                Role::User,
                Value::from(crate::prompts::CARD_QUOTED),
            ));
            let thinking = round.thinking;
            return self.request(round, input, thinking, at);
        } else if round.lookup.is_none() && round.tools.external(&actions) {
            return self.followup(round, input, actions, receipt.row, at);
        } else if round.mode == Mode::Mention
            && round.lookup.is_none()
            && actions
                .iter()
                .any(|a| matches!(a, Action::Recall { .. } | Action::Who { .. }))
        {
            let kinds = actions
                .iter()
                .map(Action::kind)
                .filter(|&k| matches!(k, "recall" | "who"))
                .collect::<std::collections::BTreeSet<_>>();
            self.store.set_outcome(
                receipt.row,
                &kinds.into_iter().collect::<Vec<_>>().join("+"),
            )?;
            // 查询和写入不能混用。拒绝把夹带的写卡、记忆原文带进二次请求或共享历史。
            let raw = if actions
                .iter()
                .all(|a| matches!(a, Action::Recall { .. } | Action::Who { .. }))
                && !actions::mentions_kinds(&raw, &["memory", "card", "dm_memory"])
            {
                raw
            } else {
                actions::dump_actions(
                    &actions
                        .iter()
                        .filter(|a| matches!(a, Action::Recall { .. } | Action::Who { .. }))
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            };
            let sections = self.lookup(&mut round, &actions)?;
            let next = crate::render::render_tool_result(
                &[],
                &[],
                &sections,
                &[],
                &crate::render::ToolOptions {
                    files: false,
                    targets: &round.targets,
                    ..Default::default()
                },
            );
            round.lookup = Some((
                input.last().ok_or(Error::InvalidQuery)?.content.clone(),
                raw.clone(),
            ));
            input.push(ChatMessage::new(Role::Assistant, Value::String(raw)));
            input.push(ChatMessage::new(Role::User, next));
            round.retried = false;
            let thinking = round.thinking;
            return self.request(round, input, thinking, at);
        }
        self.retire(&round, &Ok(true));
        let content = input.pop().ok_or(Error::InvalidQuery)?.content;
        let id = round.lease.room.id;
        let result = self.commit(round, content, completion, receipt.row, at);
        if result.is_err() {
            self.store.set_outcome(receipt.row, "error")?;
            if let Some(st) = self.channels.get_mut(&id) {
                st.error_until = at + 60.;
            }
        }
        result
    }

    /// 即使落库失败也不自动重发同一次请求。已被清空或换服替代的请求不能改变新队列。
    /// 只是用到的资料、设置在等模型时变了的，点名留在队列里重新回答，不能悄悄丢掉。
    fn retire(&mut self, round: &Round, live: &Result<bool>) -> Option<u64> {
        let id = round.lease.room.id;
        let room = self.channels.get(&id)?.room;
        let disabled = matches!(live, Ok(false))
            && !(self.allowed(room).unwrap_or(false)
                && channel::same_home(self.store, room).unwrap_or(false));
        let st = self.channels.get_mut(&id)?;
        if !round.lease.matches(st) {
            return None;
        }
        if disabled {
            st.clear();
            return None;
        }
        if matches!(live, Ok(false)) {
            st.forget_context();
            if st.restarts < MAX_RESTARTS {
                st.restarts += 1;
                return None;
            }
        }
        st.restarts = 0;
        st.queue.take_triggers(&round.lease.ids).pop()
    }

    fn failed(
        &mut self,
        round: Round,
        hold: Reservation<'a>,
        failure: Failure,
        at: f64,
    ) -> Result<Step<'a>> {
        let live = self.live(&round.lease);
        let last = self.retire(&round, &live);
        let (status, cancelled) = match failure {
            Failure::Ledger(err) => return Err(err),
            Failure::Cancelled(usage) => {
                if usage.is_some() {
                    hold.fail(usage, at)?;
                }
                (None, true)
            }
            Failure::Timeout => {
                hold.timeout(at)?;
                (None, false)
            }
            Failure::Rejected { status, usage } => {
                hold.fail(usage, at)?;
                (status, false)
            }
        };
        if !live? {
            return Ok(if cancelled {
                Step::Idle
            } else {
                give_up(round, last)
            });
        }
        let room = round.lease.room;
        if matches!(status, Some(400 | 422)) {
            self.vet(round.sync.key, false)?;
            if let Some(origin) = round.sync.origin {
                self.vet(origin, false)?;
            }
        }
        let st = self.channels.get_mut(&room.id).unwrap();
        match status {
            Some(401) => self.paused_until = at + 3600.,
            Some(402) => self.paused_until = at + 600.,
            Some(400 | 413 | 422) => {
                st.queue
                    .messages
                    .retain(|m| !round.lease.ids.contains(&m.message_id));
                st.queue.omitted = 0;
            }
            _ => st.error_until = at + 60.,
        }
        let view = self.settings.view(room.context());
        let policy = Policy::new(
            self.store,
            self.cfg,
            &view,
            sql_id(room.id)?,
            room.dm.is_some(),
        )?;
        st.schedule.defer(&policy, round.mode, at, (self.roll)());
        if let Some(mid) = last
            && !cancelled
        {
            let mut out = Outbox::new(round.lease, round.mode);
            out.react(mid, "⚠️");
            return Ok(Step::Send(out));
        }
        Ok(Step::Idle)
    }

    fn commit(
        &mut self,
        mut round: Round,
        content: Value,
        completion: Completion,
        row: i64,
        at: f64,
    ) -> Result<Step<'a>> {
        // 等模型的时候换了分类：之后按现在的位置和设置办。
        round.lease.room = self.channels[&round.lease.room.id].room;
        let room = round.lease.room;
        let cid = sql_id(room.id)?;
        self.vet(round.sync.key, true)?;
        if round.sync.past_vetted {
            self.vet(cid, true)?;
        }
        let (mut actions, mut stored) = interpret(&round, &completion);
        let recited = round.memory.recited(&actions);
        if let Some(mut original) = round.rewrite.take() {
            let chat = |a: &Action| {
                matches!(
                    a,
                    Action::React { .. }
                        | Action::Reply { .. }
                        | Action::Sticker { .. }
                        | Action::Meme { .. }
                        | Action::Pick { .. }
                )
            };
            original.retain(|a| !chat(a));
            original.extend(actions.into_iter().filter(chat));
            if !original.iter().any(chat)
                && let Some(&sid) = round.targets.last()
            {
                original.push(Action::React {
                    to: Some(sid),
                    emoji: "🤐".into(),
                });
            }
            actions = original;
            stored = actions::dump_actions(&actions);
        }
        let view = self.settings.view(room.context());
        let screened = round.memory.screen(&mut actions, &round.targets);
        if round.memory.screen_cards(
            self.memory_env(room, &round.sync, &view, at),
            &round.numbered,
            &mut actions,
        )? || screened
        {
            stored = actions::dump_actions(&actions);
        }
        if round.sync.foreign {
            let shared = self
                .cards
                .map(CardStore::shared)
                .transpose()?
                .unwrap_or_default();
            let kinds = if shared {
                vec!["memory"]
            } else {
                vec!["memory", "card"]
            };
            if actions::mentions_kinds(&stored, &kinds) {
                let clean = actions
                    .iter()
                    .filter(|a| !kinds.contains(&a.kind()))
                    .cloned()
                    .collect::<Vec<_>>();
                stored = actions::dump_actions(&clean);
            }
        }
        let assigned = round
            .numbered
            .iter()
            .map(|(sid, m)| Assignment {
                short_id: i64::from(*sid),
                message_id: m.message_id as i64,
                author_id: (!m.is_bot).then_some(m.author_id as i64),
                author_name: Some(m.author_name.clone()),
            })
            .collect::<Vec<_>>();
        let mut shown = self.channels[&room.id].shown.clone();
        let (mut first, raw, extra) = if let Some((user, lookup)) = round.lookup.take() {
            (user, lookup, Some((content, stored)))
        } else {
            (content, stored, None)
        };
        round.shared.strip_dm_context(&mut first)?;
        self.store.append_round_with(
            &mut round.conv,
            first,
            &raw,
            &assigned,
            round.started,
            round.sync.origin,
            |turn, _| {
                round.memory.mark(self.store, &mut shown, turn)?;
                if let Some((user, answer)) = extra {
                    self.store.append_lookup(
                        round.sync.key,
                        &user,
                        &answer,
                        at,
                        round.sync.origin,
                    )?;
                }
                Ok(())
            },
        )?;
        self.maintenance
            .observe(round.sync.key, completion.usage.prompt_tokens, at);
        let st = self.channels.get_mut(&room.id).unwrap();
        st.media.commit(&round.tools, &round.conv);
        st.shown = shown;
        st.digests.append(&mut round.shared.marks);
        if let Some(listed) = round.shared.listed.take() {
            st.listed = Some(listed);
        }
        st.queue
            .messages
            .retain(|m| !round.lease.ids.contains(&m.message_id));
        st.queue.omitted = 0;
        st.error_until = 0.;
        for (mid, note) in &round.edits {
            if st.edit_notes.get(mid) == Some(note) {
                st.edit_notes.remove(mid);
            }
        }
        self.reminders.ack_notes(cid, round.reminder_notes);
        if !round.notes.is_empty() {
            self.store.drop_channel_notes(&round.notes)?;
        }
        // 等模型的时候改了、删了的消息：记录现在补改。删掉的不再当成叫它，也不照它记东西。
        for (mid, fix) in &self.channels[&room.id].fixes {
            if let Some(new) = fix {
                if let Some((_, old)) = round
                    .numbered
                    .iter_mut()
                    .find(|(_, m)| m.message_id == *mid)
                {
                    old.text.clone_from(&new.text);
                    old.authored_text.clone_from(&new.authored_text);
                }
            } else {
                round.numbered.retain(|(_, m)| m.message_id != *mid);
            }
        }
        round
            .targets
            .retain(|sid| round.numbered.iter().any(|(n, _)| n == sid));
        self.settle_fixes(room.id, at)?;
        let view = self.settings.view(room.context());
        let explicit_react = actions.iter().any(|a| matches!(a, Action::React { .. }));
        let withdrawals = round.memory.apply(
            self.memory_env(room, &round.sync, &view, at),
            &round.numbered,
            &mut actions,
            at,
        )?;
        let quiet = !withdrawals.is_empty();
        for user in withdrawals {
            self.withdraw_dm_memory(Some(user), None)?;
        }
        *round.lease.access = self.access(room)?;
        let st = self.channels.get_mut(&room.id).unwrap();
        let view = self.settings.view(room.context());
        let mut dropped = false;
        actions.retain_mut(|a| match a {
            Action::Sticker { name, .. } => {
                let wanted = name.trim().to_lowercase();
                if let Some(real) = round.stickers.iter().find(|n| {
                    n.to_lowercase() == wanted
                        || neutralize(&one_line(n, 30)).to_lowercase() == wanted
                }) {
                    name.clone_from(real);
                    true
                } else {
                    dropped = true;
                    false
                }
            }
            Action::Meme { .. } | Action::Pick { .. } => {
                let valid = round.tools.select(a, room.guild, self.tools.as_ref());
                dropped |= !valid;
                valid
            }
            Action::React { to, .. } => {
                to.is_some_and(|s| round.messages.contains_key(&i64::from(s)))
            }
            Action::Reply { .. } | Action::Remind { .. } => true,
            _ => false,
        });
        let cards = self.reminders.actions(
            &ReminderRound {
                guild_id: sql_id(room.guild)?,
                channel_id: cid,
                private: room.dm.is_some(),
                enabled: view.get("reminders").and_then(Value::as_bool) == Some(true),
                kind: round.kind(),
                now: at,
                numbered: &round.numbered,
                targets: &round.targets,
                deleted: st.deleted.make_contiguous(),
                people: &[],
            },
            &actions,
        )?;
        actions.retain(|a| !matches!(a, Action::Remind { .. }));
        if dropped
            && actions.is_empty()
            && let Some(&sid) = round.targets.last()
        {
            actions.push(Action::React {
                to: Some(sid),
                emoji: "👍".into(),
            });
        }
        let outcome = if recited {
            "recited"
        } else if actions.iter().any(|a| {
            matches!(
                a,
                Action::Reply { .. }
                    | Action::Sticker { .. }
                    | Action::Meme { .. }
                    | Action::Pick { .. }
            )
        }) {
            "reply"
        } else if actions
            .iter()
            .any(|a| matches!(a, Action::React {emoji,..} if emoji!="📝" || explicit_react))
        {
            "react"
        } else {
            "pass"
        };
        let policy = Policy::new(self.store, self.cfg, &view, cid, room.dm.is_some())?;
        st.schedule
            .finish(&policy, round.mode, &actions, at, (self.roll)())?;
        if !quiet {
            self.remember_recent(&round, &actions, at);
        }
        self.store.set_outcome(row, outcome)?;
        if actions.is_empty() && cards.is_empty() {
            return Ok(Step::Idle);
        }
        Ok(Step::Send(Outbox::responses(
            round,
            &self.cfg.engine,
            actions,
            cards,
            at,
        )))
    }
}

/// 重来几次都碰上变动：不再问模型，在叫它的那条消息上加个 ⚠️。
fn give_up<'a>(mut round: Round, last: Option<u64>) -> Step<'a> {
    let Some(mid) = last else {
        return Step::Idle;
    };
    round.lease.sources.clear();
    round.lease.people.clear();
    let mut out = Outbox::new(round.lease, round.mode);
    out.react(mid, "⚠️");
    Step::Send(out)
}

fn interpret(round: &Round, completion: &Completion) -> (Vec<Action>, String) {
    let content = completion.content.as_str();
    let (mut parsed, raw) = actions::parse_response(content);
    if let Some(raw) = raw {
        return (parsed, raw.into_owned());
    }
    // 写到一半被截断：发已经写完的那几条，写了一半的那条不要。
    if completion.finish_reason.as_deref() == Some("length")
        && let Some(done) = actions::salvage_response(content)
    {
        return done;
    }
    let text = content.trim();
    if round.mode == Mode::Mention
        && !text.is_empty()
        && !text.starts_with(['{', '['])
        && !text.starts_with("```")
    {
        let to = if round.lease.room.dm.is_some() {
            None
        } else {
            round.targets.last().copied()
        };
        parsed.push(Action::Reply {
            target: Target { to, quote: false },
            messages: actions::reply_messages([text]),
        });
    }
    let stored = actions::dump_actions(&parsed);
    (parsed, stored)
}
