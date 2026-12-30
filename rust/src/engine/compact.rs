//! 摘要和记忆复查由外部驱动。只有压缩独占会话，普通复查允许新点名继续处理。
mod plan;
mod review;

pub use plan::plan_compaction;
pub use review::{Review, parse_review, same_name};

use super::{
    Engine, Failure,
    budget::{Call, Limits, Reservation},
    channel::{Room, same_home, sql_id},
    proactive::Policy,
};
use crate::{
    llm::{self, RequestOptions, Thinking},
    models::{ChannelInfo, ChatMessage, Completion},
    store::chat::{Conversation, Turn},
};
use plan::Chunk;
use review::Snapshot;
use rusqlite::Result;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::{Rc, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 每轮结束或空闲时检查真实用量和安静时长。
    Due,
    /// 立即复查未整理的记录，仍受普通预算约束。
    Review,
    /// 尝试压缩，保留最近六轮。
    Compact,
    /// 上下文过长，保留最近一轮。
    Force,
}

#[derive(Default)]
pub struct State {
    lanes: HashMap<i64, Lane>,
}

#[derive(Default)]
struct Lane {
    active: Weak<Lease>,
    window: Rc<()>,
    prompt_tokens: u64,
    last_eval: f64,
    wake: f64,
    /// 连通以前那份下次什么时候再看。断开以后不影响平时的整理。
    frozen_wake: f64,
    failed: HashMap<u64, u32>,
    bad: HashMap<u64, u32>,
    /// 上一次的摘要没写完就断了。
    cut: bool,
    // 原记录只在摘要提交成功后移出库。暂时无预算的复查只在内存保留精简过的发言。
    archived: VecDeque<Chunk>,
}

struct Lease {
    window: Weak<()>,
    key: i64,
    access: super::privacy::Access,
    summary: bool,
    members: Vec<i64>,
    // 当前复查或摘要真正使用的消息。较老的编辑只追加修订提示，原记录未必变化。
    reading: HashSet<u64>,
    // 与本批次共用队列，等待模型时仍能撤掉后面尚未发送的发言。
    planned: Rc<RefCell<VecDeque<Chunk>>>,
}

impl State {
    /// 频道暂时看不到，或者设置、分类、连通关系变了：正在进行的不算数，等着整理的发言留着，之后照新的情况整理。
    pub(super) fn pause(&mut self, channel: u64) {
        for lane in self.lanes.values_mut() {
            if lane
                .active
                .upgrade()
                .is_some_and(|l| l.members.contains(&(channel as i64)))
            {
                lane.active = Weak::new();
                lane.window = Rc::new(());
            }
        }
    }

    /// 只拿掉被删、被改的那几条。别的机器人删自己的消息之类不影响整批。
    pub(super) fn withdraw(&mut self, channel: u64, ids: &[u64]) {
        let clean = |parts: &mut VecDeque<Chunk>| {
            for part in parts {
                if part.source.room.id == channel && part.mentions(ids) {
                    part.withdraw(ids);
                }
            }
        };
        for lane in self.lanes.values_mut() {
            if let Some(lease) = lane.active.upgrade() {
                if lease.members.contains(&(channel as i64))
                    && ids.iter().any(|mid| lease.reading.contains(mid))
                {
                    lane.active = Weak::new();
                    lane.window = Rc::new(());
                } else {
                    clean(&mut lease.planned.borrow_mut());
                }
            }
            clean(&mut lane.archived);
            lane.archived.retain(|part| !part.sids.is_empty());
        }
    }

    /// 断开连通：这个频道压缩出来、还没整理的发言跟着它走。原话已经不在记录里了，丢掉就再也整理不到。
    pub(super) fn hand_over(&mut self, key: i64, channel: u64) {
        let Some(lane) = self.lanes.get_mut(&key) else {
            return;
        };
        let (mut mine, rest): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut lane.archived)
            .into_iter()
            .partition(|part| part.source.room.id == channel);
        lane.archived = rest;
        for part in &mut mine {
            part.source.joined = None;
        }
        let own = self.lanes.entry(channel as i64).or_default();
        own.archived.extend(mine);
    }

    /// 清空了记录、私信换了服务器：连同等着整理的发言一起丢掉。
    pub(super) fn invalidate(&mut self, channel: u64) {
        self.lanes.remove(&(channel as i64));
        for lane in self.lanes.values_mut() {
            if lane
                .active
                .upgrade()
                .is_some_and(|l| l.members.contains(&(channel as i64)))
            {
                lane.active = Weak::new();
                lane.window = Rc::new(());
            }
            lane.archived.retain(|part| part.source.room.id != channel);
            lane.failed.remove(&channel);
            lane.bad.remove(&channel);
        }
    }

    pub(super) fn observe(&mut self, key: i64, tokens: u64, at: f64) {
        let lane = self.lanes.entry(key).or_default();
        lane.prompt_tokens = tokens;
        lane.last_eval = at;
    }

    /// 上下文超过了模型的上限：下一次检查就强制压缩，不然之后每次点名都会失败。
    pub(super) fn oversized(&mut self, key: i64) {
        let lane = self.lanes.entry(key).or_default();
        lane.prompt_tokens = u64::MAX;
    }

    pub(super) fn busy(&self, key: i64) -> bool {
        self.lanes
            .get(&key)
            .and_then(|l| l.active.upgrade())
            .is_some_and(|lease| lease.summary)
    }

    pub fn pending(&self, key: i64) -> usize {
        self.lanes.get(&key).map_or(0, |l| l.archived.len())
    }

    fn current(&self, lease: &Rc<Lease>) -> bool {
        self.lanes
            .get(&lease.key)
            .and_then(|l| l.active.upgrade())
            .is_some_and(|l| Rc::ptr_eq(&l, lease))
    }
}

struct Batch {
    /// 连通以前的那份记录：不再往后写，也不压缩，只把没整理过的整理掉。
    frozen: bool,
    key: i64,
    guild: i64,
    members: Vec<i64>,
    planned: Rc<RefCell<VecDeque<Chunk>>>,
    compressed: bool,
    blocked: HashSet<u64>,
    remaining: usize,
}

struct ReviewWork {
    chunk: Chunk,
    snapshot: Snapshot,
    originals: Vec<Turn>,
}

enum Job {
    /// 看看大家对什么感兴趣。
    Scout,
    Summary {
        conv: Conversation,
        remove: usize,
        info: Box<ChannelInfo>,
    },
    Review(Box<ReviewWork>),
}

impl Job {
    fn kind(&self) -> &'static str {
        match self {
            Self::Scout => "bubble",
            Self::Summary { .. } => "summary",
            Self::Review(_) => "review",
        }
    }

    /// 记账时写的结果。
    fn outcome(&self) -> &'static str {
        match self {
            Self::Scout => "topics",
            job => job.kind(),
        }
    }
}

/// 预留随 Task 的所有权转移。未发送的请求可直接丢弃，已发送的请求需提交成功或失败结果。
#[must_use]
pub struct Task<'a> {
    model: &'a str,
    input: Vec<ChatMessage>,
    options: RequestOptions,
    pub(crate) hold: Reservation<'a>,
    lease: Rc<Lease>,
    room: Room,
    job: Job,
    batch: Batch,
}

impl Task<'_> {
    pub(crate) fn guard(&self) -> super::DispatchGuard {
        super::DispatchGuard::new(self.room, self.lease.window.clone())
    }

    pub fn payload(&self) -> llm::Payload<'_> {
        llm::build_payload(self.model, &self.input, &self.options)
    }
    pub fn channel(&self) -> u64 {
        self.room.id
    }
    pub fn kind(&self) -> &'static str {
        self.job.kind()
    }
    pub fn timeout_scale(&self) -> f64 {
        if self.lease.summary { 1. } else { 2. }
    }
}

impl<'a> Engine<'a> {
    /// 从真实用量决定是否压缩，从数据库恢复复查进度。不会发起网络调用。
    pub fn maintain(
        &mut self,
        channel: u64,
        info: &ChannelInfo,
        mode: Mode,
        at: f64,
    ) -> Result<Option<Task<'a>>> {
        self.maintain_once(channel, info, mode, at, &mut HashSet::new())
    }

    /// checked 仅在一次定时检查内共用。下一轮仍需识别新消息、重启或连通关系变更。
    pub(crate) fn maintain_once(
        &mut self,
        channel: u64,
        info: &ChannelInfo,
        mode: Mode,
        at: f64,
        checked: &mut HashSet<i64>,
    ) -> Result<Option<Task<'a>>> {
        // 刚出过错的频道先歇一分钟。
        let resting = |st: &super::channel::Channel| mode == Mode::Due && st.error_until > at;
        if self.channels.get(&channel).is_none_or(resting) {
            return Ok(None);
        }
        let key = self.store.conversation_key(sql_id(channel)?)?;
        let task = self.maintain_record(channel, key, info, mode, at, checked)?;
        if task.is_some() || mode != Mode::Due {
            return Ok(task);
        }
        if key >= 0 {
            return self.scout(channel, info, at);
        }
        self.review_frozen(channel, info, at)
    }

    /// 聊天停下来一阵以后，看一次这个频道的人对什么感兴趣，冒泡时用得上。
    /// 没叫它的消息只留几个小时，等到冒泡那时再看就晚了。
    fn scout(&mut self, channel: u64, info: &ChannelInfo, at: f64) -> Result<Option<Task<'a>>> {
        let (cid, Some(st)) = (sql_id(channel)?, self.channels.get(&channel)) else {
            return Ok(None);
        };
        let room = st.room;
        let guild = sql_id(room.guild)?;
        let busy = st.busy.strong_count() > 0
            || st.queue.messages.iter().any(|m| m.trigger)
            || (self.maintenance.lanes.get(&cid)).is_some_and(|l| l.active.strong_count() > 0);
        let view = self.settings.view(room.context());
        if busy
            || at < self.paused_until
            || !self.tools.as_ref().is_some_and(|t| t.can_search(&view))
            || !self.allowed(room)?
            || !same_home(self.store, room)?
        {
            return Ok(None);
        }
        let policy = Policy::new(self.store, self.cfg, &view, cid, room.dm.is_some())?;
        if !st.schedule.scout_ready(&policy, at)? {
            return Ok(None);
        }
        let limits = Limits::from_settings(&self.settings, room.context())?;
        if self.budget.over(guild, limits, at)?.0 {
            return Ok(None);
        }
        let conv = self.store.load_conversation(cid, guild)?;
        let st = self.channels.get_mut(&channel).unwrap();
        let Some(input) =
            st.schedule
                .scout_prompt(&policy, &conv, &info.bot_name, &st.queue.messages, at)?
        else {
            return Ok(None);
        };
        let Some((hold, options)) =
            self.reserve_maintenance(room, &input, &Job::Scout, false, at)?
        else {
            return Ok(None);
        };
        let batch = Batch {
            frozen: false,
            key: cid,
            guild,
            members: vec![cid],
            planned: Default::default(),
            compressed: false,
            blocked: HashSet::new(),
            remaining: 0,
        };
        self.task(
            room,
            batch,
            Job::Scout,
            (input, HashSet::new()),
            hold,
            options,
        )
        .map(Some)
    }

    /// 频道连通以后，它自己原来那份记录不再往后写，平时的整理轮不到它。
    /// 连通之前聊的、还没整理过的在这里整理。没整理成的不记成整理过，过一阵再试。
    fn review_frozen(
        &mut self,
        channel: u64,
        info: &ChannelInfo,
        at: f64,
    ) -> Result<Option<Task<'a>>> {
        let Some(room) = self.channels.get(&channel).map(|st| st.room) else {
            return Ok(None);
        };
        let key = sql_id(channel)?;
        if at < self.paused_until
            || self.cards.is_none() && self.memory.is_none()
            || !self.allowed(room)?
        {
            return Ok(None);
        }
        let lane = self.maintenance.lanes.entry(key).or_default();
        if lane.active.strong_count() > 0 || at < lane.frozen_wake {
            return Ok(None);
        }
        lane.frozen_wake = at + self.cfg.engine.review_idle_seconds;
        if !lane.archived.is_empty() {
            // 连通之前压缩出来的，原话已经不在记录里，先整理它们。
            let batch = Batch {
                frozen: true,
                key,
                guild: sql_id(room.guild)?,
                members: vec![key],
                planned: Default::default(),
                compressed: true,
                blocked: HashSet::new(),
                remaining: 4,
            };
            return self.next_review(batch, at);
        }
        if self.store.pending_review_at(key, 1)?.is_none() {
            return Ok(None);
        }
        let guild = sql_id(room.guild)?;
        let conv = self.store.load_conversation(key, guild)?;
        let Some(last) = conv.turns.last() else {
            return Ok(None);
        };
        let (parts, skip) = self.review_plan(&conv, last.id, room, info)?;
        self.advance(key, guild, &skip)?;
        let batch = Batch {
            frozen: true,
            key,
            guild,
            members: vec![key],
            planned: Rc::new(RefCell::new(parts.into())),
            compressed: false,
            blocked: HashSet::new(),
            remaining: 4,
        };
        self.next_review(batch, at)
    }

    fn maintain_record(
        &mut self,
        channel: u64,
        key: i64,
        info: &ChannelInfo,
        mode: Mode,
        at: f64,
        checked: &mut HashSet<i64>,
    ) -> Result<Option<Task<'a>>> {
        self.refresh_privacy(at)?;
        let Some(room) = self.channels.get(&channel).map(|st| st.room) else {
            return Ok(None);
        };
        if at < self.paused_until
            || !self.allowed(room)?
            || !same_home(self.store, room)?
            || info.dm_user.is_some_and(|user| room.dm != Some(user))
        {
            return Ok(None);
        }
        let lane = self.maintenance.lanes.entry(key).or_default();
        if lane.active.strong_count() > 0 {
            return Ok(None);
        }
        let ec = &self.cfg.engine;
        let limit = self
            .settings
            .get("context_budget_tokens", room.context())
            .and_then(|v| v.as_u64())
            .unwrap_or(30000);
        let compact = match mode {
            Mode::Due if lane.prompt_tokens > limit => {
                Some(lane.prompt_tokens > limit.saturating_mul(2).max(100_000))
            }
            Mode::Compact => Some(false),
            Mode::Force => Some(true),
            _ => None,
        };
        let idle_review = mode == Mode::Due && compact.is_none();
        // 连通组共用同一份历史。压缩预算按频道设置，不能让已检查的高预算频道挡住低预算频道。
        if idle_review && (at < lane.wake || key < 0 && !checked.insert(key)) {
            return Ok(None);
        }
        // 复查只需会话编号和成员，不构造聊天提示词中的跨服名称。
        let (guild, members) = if key < 0 {
            (0, self.store.sync_members(key)?)
        } else {
            (sql_id(room.guild)?, vec![key])
        };
        let mut activity = lane.last_eval;
        for cid in &members {
            if let Some(st) = self.channels.get(&(*cid as u64)) {
                if st.busy.strong_count() > 0 || st.queue.messages.iter().any(|m| m.trigger) {
                    return Ok(None);
                }
                activity = activity.max(st.schedule.last_activity_at);
            }
        }
        if idle_review && lane.archived.is_empty() {
            if at - activity < ec.review_idle_seconds
                || (self.cards.is_none() && self.memory.is_none())
            {
                return Ok(None);
            }
            let Some(latest) = self.store.pending_review_at(key, ec.review_min_rounds)? else {
                return Ok(None);
            };
            if at - latest < ec.review_idle_seconds {
                return Ok(None);
            }
        }
        let mut batch = Batch {
            frozen: false,
            key,
            guild,
            members,
            planned: Default::default(),
            compressed: false,
            blocked: HashSet::new(),
            remaining: if key < 0 { 8 } else { 4 },
        };
        let conv = if let Some(force) = compact {
            let conv = self.store.load_conversation(key, guild)?;
            let remove = plan_compaction(&conv.turns, force);
            if remove >= 2 {
                let messages = self.store.load_msgmap(key)?;
                let edited = self.edited_sids(&conv, &messages);
                let (input, reading) = plan::summary(
                    &conv,
                    remove,
                    ec.summary_max_chars,
                    &info.bot_name,
                    &messages,
                    &edited,
                );
                let job = Job::Summary {
                    conv,
                    remove,
                    info: Box::new(info.clone()),
                };
                let Some((hold, options)) =
                    self.reserve_maintenance(room, &input, &job, true, at)?
                else {
                    return Ok(None);
                };
                return self
                    .task(room, batch, job, (input, reading), hold, options)
                    .map(Some);
            }
            lane.prompt_tokens = 0;
            if mode != Mode::Due {
                return Ok(None);
            }
            Some(conv)
        } else {
            None
        };
        if !lane.archived.is_empty() {
            batch.compressed = true;
        } else {
            if self.cards.is_none() && self.memory.is_none() {
                return Ok(None);
            }
            let conv = match conv {
                Some(conv) => conv,
                None => self.store.load_conversation(key, guild)?,
            };
            let Some(last) = conv.turns.last() else {
                return Ok(None);
            };
            if mode == Mode::Due {
                let unreviewed = conv
                    .turns
                    .iter()
                    .filter(|t| t.role == "user" && t.id > conv.reviewed_upto)
                    .count();
                if unreviewed < ec.review_min_rounds.max(1)
                    || at < lane.wake
                    || at - activity.max(last.created_at) < ec.review_idle_seconds
                {
                    return Ok(None);
                }
            }
            let (parts, skip) = self.review_plan(&conv, last.id, room, info)?;
            self.advance(key, guild, &skip)?;
            batch.planned.replace(parts.into());
        }
        self.next_review(batch, at)
    }

    fn reserve_maintenance(
        &self,
        room: Room,
        input: &[ChatMessage],
        job: &Job,
        hard: bool,
        at: f64,
    ) -> Result<Option<(Reservation<'a>, RequestOptions)>> {
        let options = RequestOptions {
            thinking: Thinking::Off,
            json_mode: !matches!(job, Job::Summary { .. }),
            max_tokens: Some(match job {
                Job::Scout => 300,
                Job::Summary { .. } => 2000,
                Job::Review(_) => 6000,
            }),
            user_id: Some(format!("guild-{}", room.guild)),
            ..Default::default()
        };
        let limits = Limits::from_settings(&self.settings, room.context())?;
        let call = Call {
            guild_id: sql_id(room.guild)?,
            channel_id: sql_id(room.id)?,
            kind: job.kind(),
            private: room.dm.is_some(),
            owner: false,
            hard: Some(hard),
        };
        Ok(self
            .budget
            .reserve(call, limits, input, options.max_tokens, at)?
            .map(|hold| (hold, options)))
    }

    fn task(
        &mut self,
        room: Room,
        batch: Batch,
        job: Job,
        (input, reading): (Vec<ChatMessage>, HashSet<u64>),
        hold: Reservation<'a>,
        options: RequestOptions,
    ) -> Result<Task<'a>> {
        let access = self.access(room)?;
        let lane = self.maintenance.lanes.entry(batch.key).or_default();
        lane.window = Rc::new(());
        let lease = Rc::new(Lease {
            window: Rc::downgrade(&lane.window),
            key: batch.key,
            members: batch.members.clone(),
            planned: Rc::clone(&batch.planned),
            access,
            summary: matches!(job, Job::Summary { .. }),
            reading,
        });
        lane.active = Rc::downgrade(&lease);
        Ok(Task {
            model: &self.cfg.deepseek.model,
            input,
            options,
            hold,
            lease,
            room,
            job,
            batch,
        })
    }

    fn finish_chunk(&mut self, batch: &Batch, chunk: &Chunk) -> Result<()> {
        if batch.compressed {
            if let Some(lane) = self.maintenance.lanes.get_mut(&batch.key) {
                lane.archived.retain(|queued| queued.ids != chunk.ids);
            }
        } else {
            self.advance(batch.key, batch.guild, &chunk.ids)?;
        }
        Ok(())
    }

    /// 换了分类、改了开关不丢这一批：按现在的位置和两次都允许的范围整理。
    fn refresh_source(&self, chunk: &mut Chunk) {
        let src = &mut chunk.source;
        if let Some(room) = self
            .review_room(src.room.id)
            .filter(|r| (r.guild, r.dm) == (src.room.guild, src.room.dm))
        {
            src.room = room;
            src.access = src.access.both(self.review_access(room));
        }
    }

    fn valid_source(&self, batch: &Batch, chunk: &Chunk) -> Result<bool> {
        let key = batch.key;
        let src = &chunk.source;
        let room = src.room;
        if self.review_room(room.id) != Some(room)
            || !self.allowed(room)?
            || !same_home(self.store, room)?
            || !src.access.any()
            || src.access.both(self.review_access(room)) != src.access
            || !batch.frozen && self.store.conversation_key(sql_id(room.id)?)? != key
        {
            return Ok(false);
        }
        Ok(key >= 0
            || self
                .store
                .sync_joined_turns(key)?
                .get(&(room.id as i64))
                .copied()
                == src.joined)
    }

    fn next_review(&mut self, mut batch: Batch, at: f64) -> Result<Option<Task<'a>>> {
        while batch.remaining > 0 {
            // 压缩后原记录已移出库，直接读仍在接收删改事件的归档，不保留整份副本。
            let next = if batch.compressed {
                self.maintenance.lanes.get(&batch.key).and_then(|lane| {
                    lane.archived
                        .iter()
                        .find(|part| !batch.blocked.contains(&part.source.room.id))
                        .cloned()
                })
            } else {
                batch.planned.borrow_mut().pop_front()
            };
            let Some(mut chunk) = next else {
                break;
            };
            self.refresh_source(&mut chunk);
            let room = chunk.source.room;
            if batch.blocked.contains(&room.id) {
                continue;
            }
            if !self.valid_source(&batch, &chunk)? {
                if batch.compressed {
                    self.finish_chunk(&batch, &chunk)?;
                }
                continue;
            }
            let originals = if batch.compressed {
                Vec::new()
            } else {
                let turns: Vec<_> = self
                    .store
                    .record_turns(batch.key)?
                    .into_iter()
                    .filter(|t| chunk.ids.contains(&t.id))
                    .collect();
                if !chunk.refresh(&turns, batch.key, self.cfg.engine.review_max_chars) {
                    // 记录消失或已经不能按原批次整理，留待下次重新分批。
                    continue;
                }
                turns
            };
            if chunk.sids.is_empty() {
                self.finish_chunk(&batch, &chunk)?;
                continue;
            }
            let Some((input, snapshot)) = self.prepare_review(&chunk)? else {
                self.finish_chunk(&batch, &chunk)?;
                continue;
            };
            let reading = chunk.messages.values().copied().collect();
            let job = Job::Review(Box::new(ReviewWork {
                chunk,
                snapshot,
                originals,
            }));
            let Some((hold, options)) =
                self.reserve_maintenance(room, &input, &job, batch.compressed, at)?
            else {
                batch.blocked.insert(room.id);
                continue;
            };
            batch.remaining -= 1;
            return self
                .task(room, batch, job, (input, reading), hold, options)
                .map(Some);
        }
        if let Some(lane) = self.maintenance.lanes.get_mut(&batch.key) {
            let failures = lane
                .failed
                .values()
                .copied()
                .max()
                .unwrap_or_default()
                .min(5);
            lane.wake = at + self.cfg.engine.review_idle_seconds * f64::from(1_u32 << failures);
        }
        Ok(None)
    }

    /// 费用先结算。过期响应不写摘要、不写卡片和记忆，也不推进复查进度。
    pub fn finish_maintenance(
        &mut self,
        task: Task<'a>,
        result: std::result::Result<Completion, Failure>,
        at: f64,
    ) -> Result<Option<Task<'a>>> {
        let Task {
            hold,
            lease,
            room,
            job,
            mut batch,
            ..
        } = task;
        let mut bad = false;
        let mut cancelled = false;
        let completion = match result {
            Err(Failure::Ledger(err)) => return Err(err),
            Ok(c) => {
                hold.settle(c.usage, job.outcome(), at)?;
                Some(c)
            }
            Err(Failure::Cancelled(usage)) => {
                if usage.is_some() {
                    hold.fail(usage, at)?;
                }
                cancelled = true;
                None
            }
            Err(Failure::Timeout) => {
                hold.timeout(at)?;
                bad = true;
                None
            }
            Err(Failure::Rejected { status, usage }) => {
                bad = status.is_some_and(|s| s < 500 && !matches!(s, 401 | 402 | 408 | 429));
                if usage.is_some() || !lease.summary {
                    hold.fail(usage, at)?;
                }
                None
            }
        };
        self.refresh_privacy(at)?;
        let room = self
            .channels
            .get(&room.id)
            .map(|st| st.room)
            .filter(|now| (now.guild, now.dm) == (room.guild, room.dm))
            .unwrap_or(room);
        if !self.maintenance.current(&lease)
            || !lease.access.same_record(&self.access(room)?)
            || cancelled
            || !self.allowed(room)?
            || !same_home(self.store, room)?
            || !batch.frozen && self.store.conversation_key(sql_id(room.id)?)? != lease.key
        {
            return Ok(None);
        }
        let key = batch.key;
        match job {
            Job::Scout => {
                if let Some(c) = completion {
                    let view = self.settings.view(room.context());
                    Policy::new(self.store, self.cfg, &view, key, room.dm.is_some())?
                        .note_topics(&c.content, at)?;
                }
                return Ok(None);
            }
            Job::Summary {
                mut conv,
                remove,
                info,
            } => {
                let limit = self.cfg.engine.summary_max_chars;
                let lane = self.maintenance.lanes.get_mut(&key).unwrap();
                lane.prompt_tokens = 0;
                let Some(completion) = completion else {
                    return Ok(None);
                };
                let text = completion.content.trim();
                if text.is_empty() {
                    return Ok(None);
                }
                // 写得太长的照旧截短了用。还没写满字数就断了的，先留着原话，下次再压。
                // 再压还是这样就用它，不然之后每次回复都要白付一次压缩的钱。
                let cut = completion.finish_reason.as_deref() == Some("length")
                    && text.chars().count() < limit;
                if cut && !lane.cut {
                    lane.cut = true;
                    return Ok(None);
                }
                lane.cut = false;
                // 只要求压掉的那一段没变。后面新说的、改过的照样留在记录里。
                let current = self.store.load_conversation(key, batch.guild)?;
                if current.summary != conv.summary
                    || current.turns.get(..remove) != conv.turns.get(..remove)
                {
                    return Ok(None);
                }
                conv = current;
                let summary: String = text.chars().take(limit.saturating_mul(2)).collect();
                let (parts, _) = self.review_plan(&conv, conv.turns[remove - 1].id, room, &info)?;
                self.store.compact(&mut conv, &summary, remove)?;
                // “能翻哪些频道”那句可能一起压掉了，下次被叫到时重新写。
                for cid in &batch.members {
                    if let Some(st) = self.channels.get_mut(&(*cid as u64)) {
                        st.listed = None;
                    }
                }
                let lane = self.maintenance.lanes.get_mut(&key).unwrap();
                lane.archived.extend(parts);
                batch.compressed = true;
            }
            Job::Review(work) => {
                let ReviewWork {
                    chunk,
                    snapshot,
                    originals,
                } = *work;
                if !self.valid_source(&batch, &chunk)? || !snapshot.current(self, &chunk)? {
                    return Ok(None);
                }
                if !batch.compressed {
                    let current = self
                        .store
                        .record_turns(key)?
                        .into_iter()
                        .filter(|t| chunk.ids.contains(&t.id))
                        .collect::<Vec<_>>();
                    if originals != current || current.len() != chunk.ids.len() {
                        return Ok(None);
                    }
                }
                let parsed = completion.as_ref().and_then(|c| parse_review(&c.content));
                if parsed.is_none()
                    && completion
                        .as_ref()
                        .is_some_and(|c| c.finish_reason.as_deref() == Some("length"))
                {
                    bad = true;
                }
                let lane = self.maintenance.lanes.get_mut(&key).unwrap();
                if completion.is_none() || bad {
                    *lane.failed.entry(room.id).or_default() += 1;
                    if bad {
                        *lane.bad.entry(room.id).or_default() += 1;
                    }
                    if lane.bad.get(&room.id).copied().unwrap_or_default() < 3 {
                        batch.blocked.insert(room.id);
                        return self.next_review(batch, at);
                    }
                }
                lane.failed.remove(&room.id);
                lane.bad.remove(&room.id);
                if let Some(review) = parsed {
                    snapshot.apply(self, &chunk, review, at)?;
                }
                self.finish_chunk(&batch, &chunk)?;
                if !self.maintenance.current(&lease)
                    || !lease.access.same_record(&self.access(room)?)
                {
                    return Ok(None);
                }
            }
        }
        self.next_review(batch, at)
    }
}
