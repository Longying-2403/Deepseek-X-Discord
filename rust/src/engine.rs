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
pub mod persona;
mod privacy;
mod round;
mod sharing;
pub mod status;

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

/// 结果因为撤回记忆、改设置、改了要它办的事而作废时，同一批点名最多重来几次。还不行就加个 ⚠️，不一直花钱。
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
    songs: SlidingWindow<(u64, u64)>,
    paused_until: f64,
    /// 不等回话就要加的反应：频道、消息、表情。
    marks: Vec<(u64, u64, &'static str)>,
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
    /// 最后叫它的那条消息。
    pub(crate) fn last_call(&self) -> Option<u64> {
        let last = self.round.targets.last()?;
        let mut all = self.round.numbered.iter();
        all.find(|(sid, _)| sid == last).map(|(_, m)| m.message_id)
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
            songs: SlidingWindow::default(),
            settings: Settings::with_store(&cfg.defaults, store)
                .map_err(|_| Error::InvalidQuery)?,
            reminders: Reminders::new(store, cfg),
            budget: Budget::new(store, cfg)?,
            tools: None,
            paused_until: 0.,
            marks: Vec::new(),
            roll: rand::random::<f64>,
        })
    }

    pub fn take_marks(&mut self) -> Vec<(u64, u64, &'static str)> {
        std::mem::take(&mut self.marks)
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
            // 这批消息已经答过：重说没成就不发照念的那些话，别的照办。
            Err(Failure::Ledger(err)) => return Err(err),
            Err(failure @ (Failure::Timeout | Failure::Rejected { .. }))
                if round.rewrite.is_some()
                    && !round.lease.withdrawn()
                    && self.round_live(&round, at)? =>
            {
                if let Failure::Rejected { status, usage } = failure {
                    hold.fail(usage, at)?;
                    self.pause_on(status, at);
                } else {
                    hold.timeout(at)?;
                }
                input.truncate(input.len().saturating_sub(2));
                let row = round.rewrite.as_ref().map_or(0, |(_, row)| *row);
                return self.close(round, input, Completion::default(), row, at);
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
                    && !actions::complete_response(&completion.content)));
        // 截断重试会复用完整请求，不能再把刚撤回的原话发给模型。
        let live = live.map(|ok| ok && !(retry && round.lease.withdrawn()));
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
        round.spent += receipt.cost;
        if retry {
            round.retried = true;
            return self.request(round, input, Thinking::Off, at);
        }
        let (actions, _) = interpret(&round, &completion);
        let picked = if round.rewrite.is_none() {
            self.pick(&round, &actions, at)?
        } else {
            Vec::new()
        };
        let stale = if round.needs_clean_input(&actions) {
            true
        } else if picked.is_empty() {
            let earlier = round.rewrite.iter().flat_map(|(first, _)| first);
            let ops = earlier.chain(&actions).filter(|a| !tools::is_tool(a));
            round.outdated(ops)
        } else {
            round.outdated(picked.iter())
        };
        if stale {
            // 照旧话办不对，提到刚删掉的话也不合适：这份不要，拿现在的内容重新问。
            self.store.set_outcome(receipt.row, "discarded")?;
            let (room, why) = (round.lease.room, "原话改了或删了，重新回答");
            crate::info!("{} {why} | ${:.5}", self.log_name(room), round.spent);
            self.decided(room, why.into());
            let last = self.again(&round);
            return Ok(give_up(round, last));
        }
        if round.rewrite.is_some() {
            input.truncate(input.len().saturating_sub(2));
        } else if !picked.is_empty() {
            return self.tool_step(round, input, picked, receipt.row, at);
        } else if round.mode == Mode::Mention && round.memory.recited(&actions) {
            self.store.set_outcome(receipt.row, "recited")?;
            round.rewrite = Some((actions, receipt.row));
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
        }

        self.close(round, input, completion, receipt.row, at)
    }

    /// 这一轮不用再问了：写进记录，准备发送。
    fn close(
        &mut self,
        round: Round,
        mut input: Vec<ChatMessage>,
        completion: Completion,
        row: i64,
        at: f64,
    ) -> Result<Step<'a>> {
        self.retire(&round, &Ok(true));
        let content = input.pop().ok_or(Error::InvalidQuery)?.content;
        let id = round.lease.room.id;
        let result = self.commit(round, content, completion, row, at);
        if result.is_err() {
            self.store.set_outcome(row, "error")?;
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
            return self.again(round);
        }
        st.restarts = 0;
        st.queue.take_triggers(&round.lease.batch.ids).pop()
    }

    /// 这份回答不能用，点名留在队列里重新回答。已经办过事、或者重来几次还不行，就不再问了，
    /// 返回最后叫它的那条，由调用方加个 ⚠️。
    fn again(&mut self, round: &Round) -> Option<u64> {
        let st = self.channels.get_mut(&round.lease.room.id)?;
        if st.restarts < MAX_RESTARTS && !round.acted {
            st.restarts += 1;
            return None;
        }
        st.restarts = 0;
        st.queue.take_triggers(&round.lease.batch.ids).pop()
    }

    fn failed(
        &mut self,
        round: Round,
        hold: Reservation<'a>,
        failure: Failure,
        at: f64,
    ) -> Result<Step<'a>> {
        let live = self
            .live(&round.lease)
            .map(|ok| ok && !round.lease.withdrawn());
        let last = self.retire(&round, &live);
        let problem = match &failure {
            Failure::Timeout => "超时".to_owned(),
            Failure::Rejected { status: None, .. } => "连不上".into(),
            Failure::Rejected { status, .. } => format!("HTTP {}", status.unwrap_or_default()),
            Failure::Ledger(_) | Failure::Cancelled(_) => String::new(),
        };
        if !problem.is_empty() {
            let name = self.log_name(round.lease.room);
            crate::warning!("{name} DeepSeek 调用失败：{problem}");
            self.decided(round.lease.room, format!("出错：{problem}"));
        }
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
        self.pause_on(status, at);
        if status == Some(413) {
            self.maintenance.oversized(round.sync.key);
        }
        let st = self.channels.get_mut(&room.id).unwrap();
        match status {
            Some(401 | 402) => {}
            Some(400 | 413 | 422) => {
                st.queue
                    .messages
                    .retain(|m| !round.lease.batch.ids.contains(&m.message_id));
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

    /// key 不对或余额不足：先停一阵，别一直白问。
    fn pause_on(&mut self, status: Option<u16>, at: f64) {
        match status {
            Some(401) => {
                crate::error!(
                    "DeepSeek API key 无效，暂停 1 小时。请检查 .env 里的 DEEPSEEK_API_KEY。"
                );
                self.paused_until = at + 3600.;
            }
            Some(402) => {
                crate::error!("DeepSeek 余额不足，暂停 10 分钟。请到 platform.deepseek.com 充值。");
                self.paused_until = at + 600.;
            }
            _ => {}
        }
    }

    fn commit(
        &mut self,
        mut round: Round,
        mut content: Value,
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
        // 模型的额外字段也可能带出引用，但无法靠可见动作追踪撤回。
        if !round.lease.quotes.is_empty() {
            stored = actions::dump_actions(&actions);
        }
        let unanswered = round.rewrite.is_some() && completion.content.trim().is_empty();
        let recited = unanswered || round.memory.recited(&actions);
        if let Some((mut original, _)) = round.rewrite.take() {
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
        // 在删减点名列表之前核对提醒的原发起人，不能回落到另一位用户。
        let before = actions.len();
        let calls_unchanged = round
            .numbered
            .iter()
            .all(|(_, m)| !m.trigger || round.source_current(m.message_id));
        actions.retain(|a| match a {
            Action::Remind { to, .. } => round.caller(*to).is_some(),
            Action::Card { to, .. } => round
                .numbered
                .iter()
                .any(|(n, m)| n == to && round.source_current(m.message_id)),
            // 记忆动作没有来源编号，原点名发生变化时不能拿其他人的话作授权。
            Action::Memory(_) | Action::DmMemory(_) => calls_unchanged,
            _ => !tools::is_tool(a),
        });
        if actions.len() != before {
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
        let withdrawn = round.lease.withdrawn();
        let mut steps = std::mem::take(&mut round.steps);
        if withdrawn {
            // 翻记录的中间问答也可能含有撤回的原文。只留下最初的问题和最终的可用动作。
            if let Some((question, _)) = steps.drain(..).next() {
                content = question;
            }
            stored = actions::dump_actions(&actions);
        }
        steps.push((content, stored));
        let rest = steps.split_off(1);
        let (mut first, raw) = steps.pop().ok_or(Error::InvalidQuery)?;
        round.shared.strip_context(&mut first, withdrawn)?;
        for (index, (user, _)) in rest.iter().enumerate() {
            if let Some(parts) = round.shared.attached.get_mut(&(index + 1)) {
                parts.locate(0, crate::store::sources::text_lines(user));
            }
        }
        let save_sources = |index, turn, assistant, answer: &str| -> Result<()> {
            round.tools.documents.save(self.store, index, turn)?;
            if !withdrawn && let Some(parts) = round.shared.attached.get(&index) {
                parts.save(self.store, turn)?;
            }
            privacy::Quote::record(&round.lease.quotes, &round.lease.asked, answer)
                .save(self.store, assistant)
        };
        let mut reply_turn = None;
        self.store.append_round_with(
            &mut round.conv,
            first,
            &raw,
            &assigned,
            round.started,
            round.sync.origin,
            |turn, assistant| {
                reply_turn = Some(assistant);
                round.memory.mark(self.store, &mut shown, turn)?;
                save_sources(0, turn, assistant, &raw)?;
                for (index, (user, answer)) in rest.into_iter().enumerate() {
                    let (lookup, reply) = self.store.append_lookup(
                        round.sync.key,
                        &user,
                        &answer,
                        at,
                        round.sync.origin,
                    )?;
                    save_sources(index + 1, lookup, reply, &answer)?;
                    reply_turn = Some(reply);
                }
                Ok(())
            },
        )?;
        round.lease.reply_turn = reply_turn;
        if !unanswered {
            self.maintenance
                .observe(round.sync.key, completion.usage.prompt_tokens, at);
        }
        let st = self.channels.get_mut(&room.id).unwrap();
        st.media.commit(&round.tools, &round.conv);
        st.shown = shown;
        st.digests.append(&mut round.shared.marks);
        if let Some(listed) = round.shared.listed.take() {
            st.listed = Some(listed);
        }
        st.queue
            .messages
            .retain(|m| !round.lease.batch.ids.contains(&m.message_id));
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
        // 提醒别人时按名字找人，不只认这一轮里出现过的。
        let asked = actions.iter().any(|a| {
            matches!(a, Action::Remind { op: actions::ReminderOp::Add { who, .. }, .. } if !who.is_empty())
        });
        let people = if asked && room.dm.is_none() {
            self.known_people(room.id)?
        } else {
            Vec::new()
        };
        let view = self.settings.view(room.context());
        let st = self.channels.get_mut(&room.id).unwrap();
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
                people: &people,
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
        self.log_round(&round, outcome, &actions, &completion);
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
    round.lease.quotes = Default::default();
    let mut out = Outbox::new(round.lease, round.mode);
    out.react(mid, "⚠️");
    Step::Send(out)
}

fn interpret(round: &Round, completion: &Completion) -> (Vec<Action>, String) {
    let content = completion.content.as_str();
    let cut = completion.finish_reason.as_deref() == Some("length")
        && !actions::complete_response(content);
    let mut parsed = Vec::new();
    if !cut {
        let (whole, raw) = actions::parse_response(content);
        if let Some(raw) = raw {
            return (whole, raw.into_owned());
        }
    } else {
        // 截断的数组可能恰好包着完整的对象，不能让宽松解析把它当成独立指令。
        let (kept, stored) = actions::salvage_response(content)
            .unwrap_or_else(|| (Vec::new(), actions::dump_actions(&[])));
        // 一个大括号都没有，就是没按格式写的一大段话，照旧发出去。
        if !kept.is_empty() || content.contains('{') {
            return (kept, stored);
        }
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
