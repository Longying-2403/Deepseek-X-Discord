//! 事件入口。私信只采用绑定服务器的设置，连通频道共享历史，单独检查发送权限。
use super::{
    Engine,
    proactive::{Policy, Schedule},
};
use crate::{
    models::{ChannelPlace, IncomingMessage},
    settings::Context,
    store::Store,
};
use rusqlite::{Error, Result};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    rc::{Rc, Weak},
};

pub(super) fn sql_id(id: u64) -> Result<i64> {
    i64::try_from(id).map_err(|_| Error::InvalidQuery)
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
    pub busy: Weak<HashSet<u64>>,
    window: Rc<()>,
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
        }
    }

    pub fn reserve(&mut self, access: super::privacy::Access) -> Lease {
        let ids = Rc::new(self.queue.messages.iter().map(|m| m.message_id).collect());
        self.busy = Rc::downgrade(&ids);
        self.window = Rc::new(());
        Lease {
            window: Rc::downgrade(&self.window),
            room: self.room,
            access: Box::new(access),
            sources: Vec::new(),
            ids,
        }
    }

    pub fn invalidate(&mut self) {
        self.busy = Weak::new();
        self.window = Rc::new(());
    }

    pub fn clear(&mut self) {
        self.invalidate();
        self.queue = Queue::default();
        self.edit_notes.clear();
        self.typing = None;
        self.forget_context();
    }

    pub fn forget_context(&mut self) {
        self.media = Default::default();
        self.shown = Default::default();
        self.listed = None;
        self.digests.clear();
    }
}

pub(super) struct Lease {
    pub window: Weak<()>,
    pub room: Room,
    pub access: Box<super::privacy::Access>,
    pub sources: Vec<super::privacy::Revision>,
    pub ids: Rc<HashSet<u64>>,
}

/// 跨越等待点后使用，不借用引擎，也不延长频道、隐私或设置授权的寿命。
#[derive(Clone)]
pub(crate) struct DispatchGuard {
    window: Weak<()>,
    epoch: super::privacy::Revision,
    settings: super::privacy::Revision,
    sources: Vec<super::privacy::Revision>,
    room: Room,
}

impl DispatchGuard {
    pub(super) fn new(room: Room, window: Weak<()>, access: &super::privacy::Access) -> Self {
        Self {
            window,
            epoch: access.epoch.clone(),
            settings: access.settings.clone(),
            sources: Vec::new(),
            room,
        }
    }

    pub(crate) fn live(&self) -> bool {
        self.window.strong_count() != 0
            && self.epoch.live()
            && self.settings.live()
            && self.sources.iter().all(super::privacy::Revision::live)
    }

    pub(crate) fn channel(&self) -> u64 {
        self.room.id
    }

    pub(crate) fn home(&self) -> Option<(u64, u64)> {
        self.room.dm.map(|user| (user, self.room.guild))
    }

    pub(crate) fn current(&self, db: &Store) -> bool {
        self.live() && (self.room.dm.is_none() || same_home(db, self.room).unwrap_or(false))
    }
}

impl Lease {
    pub fn guard(&self) -> DispatchGuard {
        let mut guard = DispatchGuard::new(self.room, self.window.clone(), &self.access);
        guard.sources.clone_from(&self.sources);
        guard
    }

    pub fn matches(&self, st: &Channel) -> bool {
        self.room == st.room
            && st
                .busy
                .upgrade()
                .is_some_and(|ids| Rc::ptr_eq(&ids, &self.ids))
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

    pub(super) fn live(&self, lease: &Lease) -> Result<bool> {
        let room = lease.room;
        if !self
            .channels
            .get(&room.id)
            .is_some_and(|st| lease.matches(st))
            || !lease.sources.iter().all(super::privacy::Revision::live)
            || !self.allowed(room)?
        {
            return Ok(false);
        }
        Ok(same_home(self.store, room)? && *lease.access == self.access(room)?)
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
        if st.room != room {
            st.invalidate();
            st.room = room;
        }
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

    /// 临时失去频道或成员资格时撤销在途任务，不删除持久化聊天。
    pub fn suspend(&mut self, channel: u64) {
        self.sources.invalidate(channel);
        self.maintenance.invalidate(channel);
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
        // 旧库中的其他频道可能已将本人的私信记忆附在历史中。
        self.maintenance.invalidate(channel);
        self.recent.remove_channel(channel);
        self.invalidate_access();
        for affected in changed {
            if let Some(st) = self.channels.get_mut(&(affected as u64)) {
                st.invalidate();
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

    /// 网关会话已失效。翻记录等后续步骤还没提交时，首次请求可能已计费，
    /// 只消费该轮的触发，保留网关补发的新点名和用户后来编辑过的消息。
    pub(crate) fn expire_session(&mut self) {
        self.invalidate_access();
        for st in self.channels.values_mut() {
            if let Some(ids) = st.busy.upgrade() {
                st.queue.take_triggers(&ids);
            }
        }
    }

    pub fn housekeep(&mut self, at: f64) -> Result<()> {
        let ec = &self.cfg.engine;
        self.limiter.prune(60., at);
        self.sources.prune();
        self.recent.prune(at, ec.share_recent_hours);
        let mut idle = Vec::new();
        for (&channel, st) in &mut self.channels {
            st.queue
                .prune(at - ec.pending_max_age_seconds, ec.max_pending_messages);
            if !st.queue.messages.is_empty()
                || !st.edit_notes.is_empty()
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

    /// 尚未提交的编辑直接更新缓冲。若它已有在途请求，使旧请求失效并保留新版触发。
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
            if let Some(m) = st.queue.messages.iter_mut().find(|m| m.message_id == mid) {
                if update.author_id != m.author_id || update.is_bot != m.is_bot {
                    return Ok(());
                }
                if self.tools.is_some() {
                    st.media.note(&mut update);
                }
                let called = m.addressed();
                m.images = update.images;
                m.files = update.files;
                m.links = update.links;
                m.stickers = update.stickers;
                m.awaiting_embeds = update.awaiting_embeds;
                if !edited {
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
                if st.busy.upgrade().is_some_and(|ids| ids.contains(&mid)) {
                    st.invalidate();
                }
                return Ok(());
            }
        }
        let keys = self.store.message_keys(&[sql_id(mid)?])?;
        if !edited || update.is_bot {
            return Ok(());
        }
        let recent = self.recent.remove(room.id, &[mid]);
        if recent || !keys.is_empty() {
            self.sources.invalidate(room.id);
        }
        if keys.is_empty() {
            return Ok(());
        }
        self.maintenance.invalidate(room.id);
        if self.tools.is_some()
            && let Some(st) = self.channels.get_mut(&room.id)
        {
            st.media.note(&mut update);
        }
        if keys.iter().any(|&k| k < 0) || self.store.sync_of(sql_id(room.id)?)?.is_some() {
            self.invalidate_shared(&keys)?;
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
        st.invalidate();
        if let Some(note) = note {
            st.edit_notes.insert(mid, note);
        } else {
            st.edit_notes.remove(&mid);
        }
        Ok(())
    }

    pub fn handle_delete(&mut self, channel: u64, ids: &[u64]) -> Result<()> {
        let keys = ids
            .iter()
            .copied()
            .map(sql_id)
            .collect::<Result<Vec<_>>>()?;
        let used = !self.store.message_rows(sql_id(channel)?, &keys)?.is_empty();
        self.maintenance.invalidate(channel);
        let recent = self.recent.remove(channel, ids);
        let history = self.store.message_keys(&keys)?;
        if recent || !history.is_empty() {
            self.sources.invalidate(channel);
        }
        self.invalidate_shared(&history)?;
        self.store.delete_messages(sql_id(channel)?, &keys)?;
        if let Some(st) = self.channels.get_mut(&channel) {
            st.queue.messages.retain(|m| !ids.contains(&m.message_id));
            st.media.remove(ids);
            if used
                || st
                    .busy
                    .upgrade()
                    .is_some_and(|batch| ids.iter().any(|id| batch.contains(id)))
            {
                st.invalidate();
            }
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

    fn invalidate_shared(&mut self, keys: &std::collections::BTreeSet<i64>) -> Result<()> {
        for &key in keys.iter().filter(|&&k| k < 0) {
            for id in self.store.sync_members(key)? {
                self.maintenance.invalidate(id as u64);
                if let Some(st) = self.channels.get_mut(&(id as u64)) {
                    st.invalidate();
                }
            }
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
