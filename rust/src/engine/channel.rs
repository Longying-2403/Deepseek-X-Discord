//! 事件入口。私信只采用绑定服务器的设置，连通频道共享历史，单独检查发送权限。
use super::{
    Engine,
    privacy::Quote,
    proactive::{Policy, Schedule},
};
use crate::{
    models::{ChannelPlace, ImageKind, IncomingMessage},
    settings::Context,
    store::Store,
};
use rusqlite::{Error, Result};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    rc::{Rc, Weak},
};

pub(super) fn sql_id(id: u64) -> Result<i64> {
    i64::try_from(id).map_err(|_| Error::InvalidQuery)
}

/// 提及展开成同一个显示名，仍可能已经换了人。只比较原话和用户上传的附件，
/// 不把 Discord 补上的链接预览和更新后的下载签名当成新的指令。
fn request_changed(old: &IncomingMessage, new: &IncomingMessage) -> bool {
    let uploads_changed = match (&old.attachment_ids, &new.attachment_ids) {
        (Some(a), Some(b)) => a != b,
        _ => {
            old.files != new.files
                || !old
                    .images
                    .iter()
                    .filter(|i| i.kind != ImageKind::Preview)
                    .eq(new.images.iter().filter(|i| i.kind != ImageKind::Preview))
        }
    };
    uploads_changed
        || old.authored_text.as_deref().unwrap_or(&old.text)
            != new.authored_text.as_deref().unwrap_or(&new.text)
        || old.mentions_bot != new.mentions_bot
        || people(old) != people(new)
}

/// Discord 给的提及名单不保证顺序，只看有哪些人。
fn people(m: &IncomingMessage) -> BTreeSet<u64> {
    m.mentioned.iter().map(|&(uid, _)| uid).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Room {
    pub id: u64,
    pub guild: u64,
    pub dm: Option<u64>,
    pub parent: Option<u64>,
    pub category: Option<u64>,
}

impl Room {
    pub(super) fn from_place(id: u64, place: &ChannelPlace) -> Self {
        Self {
            id,
            guild: place.guild_id,
            dm: None,
            parent: place.parent_id,
            category: place.category_id,
        }
    }

    pub fn from_message(m: &IncomingMessage) -> Self {
        Self {
            id: m.channel_id,
            guild: m.guild_id,
            dm: m.private.then_some(m.author_id),
            parent: m.parent_id,
            category: m.category_id,
        }
    }

    pub fn context(self) -> Context {
        if self.dm.is_some() {
            Context {
                guild_id: Some(self.guild),
                ..Default::default()
            }
        } else {
            Context {
                guild_id: Some(self.guild),
                channel_id: Some(self.id),
                parent_id: self.parent,
                category_id: self.category,
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Queue {
    pub messages: Vec<IncomingMessage>,
    pub omitted: usize,
}

impl Queue {
    /// 只消费本轮的触发，保留等待模型时新来的点名。
    pub fn take_triggers(&mut self, ids: &HashSet<u64>) -> Vec<u64> {
        self.messages
            .iter_mut()
            .filter(|m| m.trigger && ids.contains(&m.message_id))
            .map(|m| {
                m.trigger = false;
                m.message_id
            })
            .collect()
    }

    pub fn prune(&mut self, cutoff: f64, limit: usize) {
        self.messages.retain(|m| m.received_at >= cutoff);
        let excess = self.messages.len().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        self.omitted += excess;
        let mut left = excess;
        self.messages.retain(|m| {
            if !m.trigger && left != 0 {
                left -= 1;
                false
            } else {
                true
            }
        });
        self.messages.drain(..left);
    }

    pub fn wait_until(&self, dm: bool, last_typing: Option<f64>) -> Option<f64> {
        if dm {
            let mut calls = self.messages.iter().filter(|m| m.trigger);
            let first = calls.next()?.received_at;
            let last = calls.next_back().map_or(first, |m| m.received_at);
            let hold = last_typing.filter(|&t| t > last).map_or(last, |t| t + 6.);
            Some((last + 3.).max(hold).min(first + 15.))
        } else {
            self.messages
                .iter()
                .filter(|m| m.trigger && m.awaiting_embeds)
                .map(|m| m.received_at + 2.)
                .reduce(f64::max)
        }
    }
}

/// 等模型的时候，这一批里的一条消息怎么了。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// 改了内容。新的在队列里，可以重新问。
    Edited,
    /// 删了，或者已经被挤出队列。
    Gone,
}

/// 普通对话可以继续，已修改或撤回的原话则不能再授权操作。改回原文也不恢复授权。
pub(super) struct Batch {
    pub ids: HashSet<u64>,
    changed: RefCell<BTreeMap<u64, Change>>,
    pub cross_server: bool,
    pub dm_revoked: Cell<bool>,
}

impl Batch {
    fn revoke(&self, id: u64, change: Change) {
        if self.ids.contains(&id) {
            self.changed.borrow_mut().insert(id, change);
        }
    }

    pub fn current(&self, id: u64) -> bool {
        self.ids.contains(&id) && !self.changed.borrow().contains_key(&id)
    }

    pub fn edited(&self, id: u64) -> bool {
        self.changed.borrow().get(&id) == Some(&Change::Edited)
    }

    pub fn gone(&self, id: u64) -> bool {
        self.changed.borrow().get(&id) == Some(&Change::Gone)
    }
}

pub(super) struct Channel {
    pub room: Room,
    pub queue: Queue,
    pub schedule: Schedule,
    pub typing: Option<f64>,
    pub error_until: f64,
    pub notice_day: Option<String>,
    pub edit_notes: BTreeMap<u64, String>,
    pub shown: super::memory::Shown,
    pub listed: Option<Vec<String>>,
    pub digests: BTreeMap<u64, u64>,
    pub deleted: VecDeque<u64>,
    pub media: super::tools::Recent,
    pub last_upload_failed: bool,
    pub media_blocked_until: f64,
    // 请求和待发送的动作独占同一个频道，意外取消时弱引用自动失效。
    pub busy: Weak<Batch>,
    window: Rc<()>,
    place: Rc<()>,
    // 模型还没答完，这一轮的消息就被改了、删了（None）：模型看到的是旧的，写进记录后再改。
    pub fixes: BTreeMap<u64, Option<Box<IncomingMessage>>>,
    // 结果因为撤回、改设置作废后，同一批点名已经重来了几次。
    pub restarts: u8,
    // 重来的次数用完时，最后叫它的那条消息。
    pub spent: Option<u64>,
    /// 最近一次的决定，给 /dsadmin 状态 看。
    pub decision: String,
}

impl Channel {
    pub(super) fn new(room: Room) -> Self {
        Self {
            room,
            queue: Queue::default(),
            schedule: Schedule::default(),
            typing: None,
            error_until: 0.,
            notice_day: None,
            edit_notes: BTreeMap::new(),
            shown: Default::default(),
            listed: None,
            digests: BTreeMap::new(),
            deleted: VecDeque::new(),
            media: Default::default(),
            last_upload_failed: false,
            media_blocked_until: 0.,
            busy: Weak::new(),
            window: Rc::new(()),
            place: Rc::new(()),
            fixes: BTreeMap::new(),
            restarts: 0,
            spent: None,
            decision: String::new(),
        }
    }

    pub fn reserve(&mut self, access: super::privacy::Access) -> Lease {
        let batch = Rc::new(Batch {
            ids: self.queue.messages.iter().map(|m| m.message_id).collect(),
            changed: RefCell::default(),
            cross_server: access.cross_server(),
            dm_revoked: Cell::new(false),
        });
        self.busy = Rc::downgrade(&batch);
        self.window = Rc::new(());
        self.fixes.clear();
        Lease {
            reply_turn: None,
            window: Rc::downgrade(&self.window),
            place: super::privacy::Revision::of(&self.place),
            people: Vec::new(),
            quotes: Rc::default(),
            asked: String::new(),
            room: self.room,
            access: Box::new(access),
            sources: Vec::new(),
            batch,
        }
    }

    pub fn invalidate(&mut self) {
        self.busy = Weak::new();
        self.window = Rc::new(());
    }

    pub fn target_deleted(&self, mid: u64) -> bool {
        // 同一轮的撤回要一直有效，即使大量新删除已将它从最近记录挤出。
        matches!(self.fixes.get(&mid), Some(None)) || self.deleted.contains(&mid)
    }

    /// 换了位置：还没发给模型的请求照新位置重做，已经在答的照常。
    pub fn relocate(&mut self, room: Room) {
        self.room = room;
        self.place = Rc::new(());
    }

    /// 模型还在答的那一轮里，叫它的消息是不是全被删了。
    fn abandoned(&self, ids: &[u64]) -> bool {
        let Some(batch) = self.busy.upgrade() else {
            return false;
        };
        let mut calls = self
            .queue
            .messages
            .iter()
            .filter(|m| m.trigger && batch.ids.contains(&m.message_id))
            .peekable();
        calls.peek().is_some() && calls.all(|m| ids.contains(&m.message_id))
    }

    pub fn clear(&mut self) {
        self.invalidate();
        self.queue = Queue::default();
        self.edit_notes.clear();
        self.typing = None;
        self.forget_context();
    }

    pub fn forget_context(&mut self) {
        // 还没回答的那几条带着的附件留着，重新回答时要看。
        let waiting = &self.queue.messages;
        self.media
            .keep(|mid| waiting.iter().any(|m| m.message_id == mid));
        self.shown = Default::default();
        self.listed = None;
        self.digests.clear();
    }
}

pub(super) struct Lease {
    /// 本轮最后一条助手记录。撤回只改这一条，即使有工具步骤或别的频道已经续写。
    pub reply_turn: Option<i64>,
    window: Weak<()>,
    place: super::privacy::Revision,
    pub room: Room,
    // 这一轮附上的私信记忆和私信里刚说过的话：谁的、写了什么。本人撤回后，提到它的那几段不再发。
    pub people: Vec<(super::privacy::Revision, Vec<String>)>,
    // 这一轮看过的别的频道的消息，和叫它的人自己说的话。
    pub quotes: Rc<Vec<Quote>>,
    pub asked: String,
    pub access: Box<super::privacy::Access>,
    // 读过的别的频道还让不让看。变成私密、关掉共享、清空记录后，整份回复都不发。
    pub sources: Vec<super::privacy::Revision>,
    pub batch: Rc<Batch>,
}

/// 跨越等待点后使用，不借用引擎，也不延长频道、隐私或设置授权的寿命。
#[derive(Clone)]
pub(crate) struct DispatchGuard {
    window: Weak<()>,
    // 只在请求模型、调用工具之前核对。已经写进记录的回复不因后来改了设置而作废。
    settings: Option<super::privacy::Revision>,
    sources: Vec<super::privacy::Revision>,
    // 第一次问模型之前才有：频道的位置，和这次要带上的别的频道的消息。
    draft: Option<(super::privacy::Revision, Rc<Vec<Quote>>)>,
    room: Room,
}

impl DispatchGuard {
    pub(super) fn new(room: Room, window: Weak<()>) -> Self {
        Self {
            window,
            settings: None,
            sources: Vec::new(),
            draft: None,
            room,
        }
    }

    pub(crate) fn live(&self) -> bool {
        self.window.strong_count() != 0
            && self
                .settings
                .as_ref()
                .is_none_or(super::privacy::Revision::live)
            && self.sources.iter().all(super::privacy::Revision::live)
            && self
                .draft
                .as_ref()
                .is_none_or(|(place, quotes)| place.live() && !quotes.iter().any(Quote::withdrawn))
    }

    /// 已发出的请求由引擎逐段检查撤回。不能因输入变化跳过私信成员复查。
    pub(crate) fn for_receipt(mut self) -> Self {
        self.draft = None;
        self
    }

    pub(crate) fn channel(&self) -> u64 {
        self.room.id
    }

    pub(crate) fn guild(&self) -> u64 {
        self.room.guild
    }

    pub(crate) fn home(&self) -> Option<(u64, u64)> {
        self.room.dm.map(|user| (user, self.room.guild))
    }

    pub(crate) fn current(&self, db: &Store) -> bool {
        self.live() && (self.room.dm.is_none() || same_home(db, self.room).unwrap_or(false))
    }
}

impl Lease {
    /// 等模型的时候被删掉的那几条，别的频道的。
    pub fn withdrawn(&self) -> impl Iterator<Item = &Quote> {
        self.quotes.iter().filter(|q| q.withdrawn())
    }

    /// 问过、办过事以后用：只有跟这一轮有关的变化才叫停。
    pub fn guard(&self) -> DispatchGuard {
        let mut guard = self.delivery_guard();
        guard.settings = Some(self.access.settings.clone());
        guard
            .sources
            .extend(self.people.iter().map(|(token, _)| token.clone()));
        guard
    }

    /// 第一次问之前用。这时重做没有代价：频道换了位置、要带上的消息被删了，都重新整理一遍再问。
    pub fn draft_guard(&self) -> DispatchGuard {
        let mut guard = self.guard();
        guard.draft = Some((self.place.clone(), Rc::clone(&self.quotes)));
        guard
    }

    pub fn delivery_guard(&self) -> DispatchGuard {
        let mut guard = DispatchGuard::new(self.room, self.window.clone());
        guard.sources.clone_from(&self.sources);
        guard
    }

    /// 已选好一段待发消息。等待 REST 时有人撤回或设置变化，回到引擎重新筛选。
    pub fn submission_guard(
        &self,
        st: &Channel,
        settings: &Rc<()>,
        text: &str,
        target: Option<super::privacy::Revision>,
    ) -> DispatchGuard {
        let mut guard = self.delivery_guard();
        // 本地目标只约束这一段，撤回时让其余回复回到队列逐条复核。
        guard.sources.extend(target);
        if !self.people.is_empty() {
            guard.settings = Some(super::privacy::Revision::of(settings));
            guard.sources.push(super::privacy::Revision::of(&st.place));
            guard.sources.extend(
                self.people
                    .iter()
                    .filter(|(t, _)| t.live())
                    .map(|(t, _)| t.clone()),
            );
        }
        let mentioned = Quote::mentioned(&self.quotes, text, &self.asked);
        guard.sources.extend(mentioned.cloned());
        guard
    }

    /// 这段话提到了别的频道里已经删掉的消息。
    pub fn leaks(&self, text: &str) -> bool {
        Quote::leaked(&self.quotes, text, &self.asked)
    }

    /// 频道换了分类仍算同一处，设置变没变另外比较。
    pub fn matches(&self, st: &Channel) -> bool {
        (self.room.id, self.room.guild, self.room.dm) == (st.room.id, st.room.guild, st.room.dm)
            && st
                .busy
                .upgrade()
                .is_some_and(|batch| Rc::ptr_eq(&batch, &self.batch))
    }
}

impl Engine<'_> {
    /// 斜杠命令和后台通知也要使用当前频道的完整设置链，即使它还没有聊天记录。
    pub(crate) fn channel_enabled(&self, id: u64, place: &ChannelPlace) -> Result<bool> {
        let room = Room::from_place(id, place);
        Ok(!place.dm && self.allowed(room)? && same_home(self.store, room)?)
    }

    pub(super) fn allowed(&self, room: Room) -> Result<bool> {
        // 不能让迟到的消息或恢复任务将频道切回旧的父频道、分类或服务器。
        if room.dm.is_none()
            && let Some((place, _)) = self.places.get(&room.id)
            && (place.dm || room != Room::from_place(room.id, place))
        {
            return Ok(false);
        }
        let key = if room.dm.is_some() { "dm" } else { "enabled" };
        Ok(self
            .settings
            .get(key, room.context())
            .and_then(|v| v.as_bool())
            == Some(true)
            && self.sync_allowed(room)?)
    }

    /// 写进记录的回复能不能发出去。只看频道还在不在、让不让说话、归属对不对，以及读过的别的频道还让不让看。
    pub(super) fn deliverable(&self, lease: &Lease) -> Result<bool> {
        let Some(st) = self
            .channels
            .get(&lease.room.id)
            .filter(|st| lease.matches(st))
        else {
            return Ok(false);
        };
        Ok(lease.sources.iter().all(super::privacy::Revision::live)
            && self.allowed(st.room)?
            && same_home(self.store, st.room)?)
    }

    /// 模型的结果还能不能用。这个频道自己的设置、共用范围变了也要重来。
    pub(super) fn live(&self, lease: &Lease) -> Result<bool> {
        Ok(self.deliverable(lease)?
            && lease.people.iter().all(|(token, _)| token.live())
            && lease
                .access
                .same(&self.access(self.channels[&lease.room.id].room)?))
    }

    /// 恢复已允许主动发言的频道时，由上层提供当前位置。无新消息时只有冒泡路径能发起请求。
    pub fn register(
        &mut self,
        channel: u64,
        guild: u64,
        parent: Option<u64>,
        category: Option<u64>,
        dm_user: Option<u64>,
    ) -> Result<bool> {
        let room = Room {
            id: channel,
            guild,
            parent,
            category,
            dm: dm_user,
        };
        if !self.allowed(room)? || !same_home(self.store, room)? {
            return Ok(false);
        }
        let st = self
            .channels
            .entry(channel)
            .or_insert_with(|| Channel::new(room));
        // 重复服务器快照不能推迟一个已经排定的冒泡。
        st.schedule.awaiting_check = st.schedule.bubble_due_at == 0.;
        Ok(true)
    }

    /// 返回本条消息是否触发点名。普通发言和其他 Bot 的消息只作为上下文。
    pub fn handle_message(&mut self, mut msg: IncomingMessage, at: f64) -> Result<bool> {
        let room = Room::from_message(&msg);
        let id = sql_id(room.id)?;
        sql_id(room.guild)?;
        sql_id(msg.author_id)?;
        sql_id(msg.message_id)?;
        // 归属以持久化的选择为准。迟到的旧服事件不能触发换服或清空新服队列。
        let home = if let Some(user) = room.dm {
            let home = self.store.dm_home(sql_id(user)?)?;
            if msg.is_bot
                || home
                    .is_some_and(|(g, cid)| g != room.guild as i64 || cid.is_some_and(|c| c != id))
            {
                return Ok(false);
            }
            home
        } else {
            None
        };
        if !self.allowed(room)? {
            if let Some(st) = self.channels.get_mut(&room.id) {
                st.clear();
            }
            return Ok(false);
        }
        if let Some(st) = self.channels.get(&room.id)
            && (st.room.dm != room.dm
                || st.deleted.contains(&msg.message_id)
                || st
                    .queue
                    .messages
                    .iter()
                    .any(|m| m.message_id == msg.message_id))
        {
            return Ok(false);
        }
        let keys = self.store.message_keys(&[sql_id(msg.message_id)?])?;
        if keys.contains(&id) || keys.contains(&self.store.conversation_key(id)?) {
            return Ok(false);
        }
        if let Some(user) = room.dm {
            if self
                .channels
                .get(&room.id)
                .is_some_and(|st| st.room.guild != room.guild)
                || self
                    .store
                    .record_guild(id)?
                    .is_some_and(|g| g != room.guild as i64)
            {
                self.move_dm(room.id, user, room.guild)?;
            } else if home != Some((room.guild as i64, Some(id))) {
                self.store.switch_dm(id, sql_id(user)?, room.guild as i64)?;
            }
        } else if !same_home(self.store, room)? {
            return Ok(false);
        }
        self.check_confidentiality(&msg);
        let view = self.settings.view(room.context());
        let policy = Policy::new(self.store, self.cfg, &view, id, msg.private)?;
        let st = self
            .channels
            .entry(room.id)
            .or_insert_with(|| Channel::new(room));
        if (st.room.guild, st.room.dm) != (room.guild, room.dm) {
            st.invalidate();
        }
        st.room = room;
        msg.received_at = at;
        msg.from_owner = !msg.is_bot && self.owner == Some(msg.author_id);
        let limit = view
            .get("mention_rate_limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(3) as usize;
        msg.trigger = msg.private
            || (msg.addressed()
                && self
                    .limiter
                    .allow((room.guild, msg.author_id), limit, 60., at));
        let trigger = msg.trigger;
        if !msg.is_bot {
            st.schedule.heard(&policy, at, (self.roll)())?;
        }
        if self.tools.is_some() {
            st.media.note(&mut msg);
        }
        st.queue.messages.push(msg);
        let ec = &self.cfg.engine;
        st.queue
            .prune(at - ec.pending_max_age_seconds, ec.max_pending_messages);
        Ok(trigger)
    }

    pub fn handle_typing(&mut self, channel: u64, at: f64) {
        if let Some(st) = self.channels.get_mut(&channel) {
            st.typing = Some(at);
            st.schedule.last_activity_at = at;
        }
    }

    pub(crate) fn tracked(&self, channel: u64) -> bool {
        self.channels.contains_key(&channel)
    }
    pub fn pending(&self, channel: u64) -> &[IncomingMessage] {
        self.channels
            .get(&channel)
            .map_or(&[], |st| &st.queue.messages)
    }

    /// 临时失去频道或成员资格时撤销在途任务，不删除持久化聊天，压缩后等着整理的发言也留着。
    pub fn suspend(&mut self, channel: u64) {
        self.sources.invalidate(channel);
        self.maintenance.pause(channel);
        self.recent.remove_channel(channel);
        if let Some(st) = self.channels.get_mut(&channel) {
            st.clear();
            st.schedule.awaiting_check = false;
            st.schedule.bubble_due_at = 0.;
        }
    }

    pub fn reset_channel(&mut self, channel: u64) -> Result<()> {
        self.sources.invalidate(channel);
        self.maintenance.invalidate(channel);
        self.recent.remove_channel(channel);
        if self.store.sync_of(sql_id(channel)?)?.is_some()
            || !self.store.origin_syncs(sql_id(channel)?)?.is_empty()
        {
            return self.reset_linked(channel);
        }
        self.store.reset_conversation(sql_id(channel)?)?;
        if let Some(st) = self.channels.get_mut(&channel) {
            st.clear();
        }
        Ok(())
    }

    /// 换服保留同一用户还没收到答复的输入，旧服的回话即使已经在打字也不再发出。
    pub fn move_dm(&mut self, channel: u64, user: u64, guild: u64) -> Result<()> {
        if self
            .channels
            .get(&channel)
            .is_some_and(|st| st.room.dm != Some(user))
        {
            return Err(Error::InvalidQuery);
        }
        let changed = self
            .store
            .switch_dm(sql_id(channel)?, sql_id(user)?, sql_id(guild)?)?;
        // 旧库中的其他频道可能已将本人的私信记忆附在历史中。那边正在进行的一轮在交回结果时核对。
        self.maintenance.invalidate(channel);
        self.recent.remove_channel(channel);
        self.sources.invalidate(channel);
        self.sources.forget_person(user);
        for affected in changed {
            if let Some(st) = self.channels.get_mut(&(affected as u64)) {
                st.forget_context();
            }
        }
        self.reminders.ack_notes(sql_id(channel)?, usize::MAX);
        if let Some(st) = self.channels.get_mut(&channel) {
            st.invalidate();
            st.room.guild = guild;
            st.forget_context();
            st.edit_notes.clear();
            st.schedule = Schedule::default();
            st.typing = None;
            st.queue
                .messages
                .retain(|m| m.author_id == user && m.private);
            for msg in &mut st.queue.messages {
                msg.moved_dm |= msg.guild_id != guild;
                msg.guild_id = guild;
            }
        }
        Ok(())
    }

    /// 网关或部分服务器离线超时。翻记录等后续步骤还没提交时，首次请求可能已计费，
    /// 只消费该轮的触发，保留网关补发的新点名和用户后来编辑过的消息。
    pub(crate) fn expire_session(&mut self, expired: impl Fn(u64) -> bool) {
        for st in self.channels.values_mut() {
            if expired(st.room.guild)
                && let Some(batch) = st.busy.upgrade()
            {
                st.queue.take_triggers(&batch.ids);
                st.invalidate();
            }
        }
    }

    pub fn housekeep(&mut self, at: f64) -> Result<()> {
        let ec = &self.cfg.engine;
        self.limiter.prune(60., at);
        self.songs.prune(60., at);
        self.sources.prune();
        self.recent.prune(at, ec.share_recent_hours);
        let mut idle = Vec::new();
        for (&channel, st) in &mut self.channels {
            st.queue
                .prune(at - ec.pending_max_age_seconds, ec.max_pending_messages);
            if !st.queue.messages.is_empty()
                || !st.edit_notes.is_empty()
                || !st.shown.is_empty()
                || st.busy.strong_count() > 0
                || st.schedule.last_activity_at + 3600. > at
                || st.error_until > at
            {
                continue;
            }
            // 仅保留目前仍可主动发言的频道，注册本身不代表获得持续授权。
            if st.schedule.awaiting_check || st.schedule.bubble_due_at > 0. {
                let cid = sql_id(channel)?;
                let view = self.settings.view(st.room.context());
                let policy = Policy::new(self.store, self.cfg, &view, cid, st.room.dm.is_some())?;
                if policy.bubble_on() && self.store.sync_of(cid)?.is_none() {
                    continue;
                }
            }
            idle.push(channel);
        }
        for channel in idle {
            self.channels.remove(&channel);
        }
        self.reminders.housekeep(at)
    }

    /// 尚未提交的编辑直接更新缓冲。模型正在答的那一批照常回答，写进记录后再改成新的样子。
    /// 要它办事的那句被改了，才按新的内容重新问，见 Round::outdated。
    pub fn handle_edit(
        &mut self,
        mut update: IncomingMessage,
        edited: bool,
        at: f64,
    ) -> Result<()> {
        let room = Room::from_message(&update);
        let mid = update.message_id;
        if !same_home(self.store, room)? {
            return Ok(());
        }
        if !self.allowed(room)? {
            if !update.private && self.store.sync_of(sql_id(room.id)?)?.is_some() {
                self.handle_delete(room.id, &[mid])?;
            }
            return Ok(());
        }
        update.from_owner = !update.is_bot && self.owner == Some(update.author_id);
        if edited && !update.is_bot {
            self.check_confidentiality(&update);
        }
        if let Some(st) = self.channels.get_mut(&room.id) {
            if st.room.guild != room.guild || st.room.dm != room.dm || st.deleted.contains(&mid) {
                return Ok(());
            }
            let batch = st.busy.upgrade().filter(|b| b.ids.contains(&mid));
            if let Some(m) = st.queue.messages.iter_mut().find(|m| m.message_id == mid) {
                if update.author_id != m.author_id || update.is_bot != m.is_bot {
                    return Ok(());
                }
                if self.tools.is_some() {
                    st.media.note(&mut update);
                }
                let changed = request_changed(m, &update);
                let called = m.addressed();
                m.attachment_ids = update.attachment_ids;
                m.images = update.images;
                m.files = update.files;
                m.links = update.links;
                m.stickers = update.stickers;
                m.awaiting_embeds = update.awaiting_embeds;
                if !edited && !changed {
                    return Ok(());
                }
                m.text = update.text;
                m.authored_text = update.authored_text;
                m.mentioned = update.mentioned;
                m.mentions_bot = update.mentions_bot;
                if !m.private && called != m.addressed() {
                    let limit = self
                        .settings
                        .get("mention_rate_limit", room.context())
                        .and_then(|v| v.as_u64())
                        .unwrap_or(3);
                    m.trigger = m.addressed()
                        && self
                            .limiter
                            .allow((room.guild, m.author_id), limit as usize, 60., at);
                }
                if !m.is_bot
                    && let Some(batch) = batch
                {
                    if changed {
                        batch.revoke(mid, Change::Edited);
                    }
                    st.fixes.insert(mid, Some(Box::new(m.clone())));
                }
                return Ok(());
            }
            // 等待期间原消息可能已经从限长队列淘汰，仍要让在途操作失效。
            if edited
                && !update.is_bot
                && let Some(batch) = batch
            {
                batch.revoke(mid, Change::Gone);
            }
        }
        let keys = self.store.message_keys(&[sql_id(mid)?])?;
        if !edited || update.is_bot {
            return Ok(());
        }
        self.recent.remove(room.id, &[mid]);
        self.maintenance.withdraw(room.id, &[mid]);
        if keys.is_empty() {
            return Ok(());
        }
        if self.tools.is_some()
            && let Some(st) = self.channels.get_mut(&room.id)
        {
            st.media.note(&mut update);
        }
        if keys.iter().any(|&k| k < 0) || self.store.sync_of(sql_id(room.id)?)?.is_some() {
            return self.sync_edit(&update, edited);
        }
        let note = self.store.revise_message(
            sql_id(room.id)?,
            &update,
            self.cfg.engine.max_chars_per_message,
        )?;
        let st = self
            .channels
            .entry(room.id)
            .or_insert_with(|| Channel::new(room));
        if let Some(note) = note {
            st.edit_notes.insert(mid, note);
        } else {
            st.edit_notes.remove(&mid);
        }
        Ok(())
    }

    /// 记录立即改写。正在进行的回复不受影响，只有叫它的消息全删了才不答，冲着被删消息的那几段不发。
    pub fn handle_delete(&mut self, channel: u64, ids: &[u64]) -> Result<()> {
        let keys = ids
            .iter()
            .copied()
            .map(sql_id)
            .collect::<Result<Vec<_>>>()?;
        self.maintenance.withdraw(channel, ids);
        self.recent.remove(channel, ids);
        self.sources.withdraw(channel, ids);
        self.store.delete_messages(sql_id(channel)?, &keys)?;
        if let Some(st) = self.channels.get_mut(&channel) {
            if st.abandoned(ids) {
                st.invalidate();
            } else if let Some(batch) = st.busy.upgrade() {
                for &id in ids.iter().filter(|id| batch.ids.contains(id)) {
                    batch.revoke(id, Change::Gone);
                    st.fixes.insert(id, None);
                }
            }
            st.queue.messages.retain(|m| !ids.contains(&m.message_id));
            st.media.remove(ids);
            for &id in ids {
                st.edit_notes.remove(&id);
                st.deleted.push_back(id);
            }
            while st.deleted.len() > 1000 {
                st.deleted.pop_front();
            }
        }
        Ok(())
    }

    /// 模型答完并写进记录之后，再把等待期间的编辑、删除改进去。
    pub(super) fn settle_fixes(&mut self, channel: u64, at: f64) -> Result<()> {
        let Some(st) = self.channels.get_mut(&channel) else {
            return Ok(());
        };
        let mut deleted = Vec::new();
        for (mid, update) in std::mem::take(&mut st.fixes) {
            match update {
                Some(message) => self.handle_edit(*message, true, at)?,
                None => deleted.push(mid),
            }
        }
        if !deleted.is_empty() {
            self.handle_delete(channel, &deleted)?;
        }
        Ok(())
    }
}

pub(super) fn same_home(store: &Store, room: Room) -> Result<bool> {
    let channel = sql_id(room.id)?;
    let guild = sql_id(room.guild)?;
    if let Some(user) = room.dm {
        if store.dm_home(sql_id(user)?)? != Some((guild, Some(channel))) {
            return Ok(false);
        }
    } else if store
        .connection()
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM dm_homes WHERE channel_id=?)")?
        .query_row([channel], |r| r.get::<_, bool>(0))?
    {
        return Ok(false);
    }
    Ok(store.record_guild(channel)?.is_none_or(|g| g == guild))
}
