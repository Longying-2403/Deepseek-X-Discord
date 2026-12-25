//! 授权变化和记忆撤回。先清理历史，成功后才允许使用新范围。
use super::{
    Engine,
    channel::{Room, sql_id},
    memory::quotes_message,
};
use crate::{
    actions::{Action, parse_actions},
    prompts::{DM_MEMORY_HEAD, format_prompt},
    render::{content_text, drop_dm_memory, neutralize},
    settings::{Context, RIGHTS, Rights},
    store::{
        CardStore, MemoryStore,
        groups::{self, GroupError},
        sources::{Fragments, Message, text_lines},
    },
    textutil::one_line,
};
use rusqlite::{Error, Result};
use std::collections::{BTreeSet, HashMap};
use std::rc::{Rc, Weak};

// 两库提交之间若进程退出，重启时按当前授权逐行复核附加块，不依赖退出时的内存缓存。
pub(super) fn attached_texts(content: &serde_json::Value, name: &str) -> Option<Vec<String>> {
    let head = format_prompt(DM_MEMORY_HEAD, &[("name", name)]);
    let text = content_text(content);
    let mut entries = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line != head {
            continue;
        }
        let mut closed = false;
        while let Some(line) = lines.next_if(|s| s.starts_with("  ")) {
            let entry = &line[2..];
            if lines.peek().is_none_or(|s| !s.starts_with("  ")) {
                entries.push(entry.strip_suffix('）')?.to_owned());
                closed = true;
            } else {
                entries.push(entry.to_owned());
            }
        }
        if !closed {
            return None;
        }
    }
    (!entries.is_empty()).then_some(entries)
}

fn still_public(content: &serde_json::Value, name: &str, allowed: &BTreeSet<String>) -> bool {
    attached_texts(content, name).is_some_and(|texts| texts.iter().all(|s| allowed.contains(s)))
}

// 任务只能持有弱引用。设置改回原值也不能恢复旧任务的权限。
#[derive(Clone)]
pub(super) struct Revision(Weak<()>);

impl PartialEq for Revision {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for Revision {}

impl Revision {
    pub(super) fn of(token: &Rc<()>) -> Self {
        Self(Rc::downgrade(token))
    }

    pub(super) fn live(&self) -> bool {
        self.0.strong_count() != 0
    }
}

/// 这一轮让模型看过的、别的频道里的一条消息。和本频道的旧消息一样，改了字照常回答，记录随后更正。
/// 被删掉以后，只有提到它的那一段不再发。
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Quote {
    pub source: Message,
    kept: Revision,
    text: String,
}

impl Quote {
    /// line 是记录里的一行，“名字：内容”。
    pub fn new(source: Message, kept: Revision, line: &str) -> Self {
        let text = line.split_once('：').map_or(line, |(_, text)| text);
        Self {
            source,
            kept,
            text: text.to_owned(),
        }
    }

    pub fn withdrawn(&self) -> bool {
        !self.kept.live()
    }

    /// 和发送时一样按分段判断，保留没有引用原话的其他回复。已经撤回的也登记，写进记录后一起清掉。
    pub fn record(quotes: &[Self], asked: &str, raw: &str) -> Fragments {
        let mut parts = Fragments::default();
        if !quotes.is_empty() {
            let mut save = |text: &str| {
                for quote in Self::quoted(quotes, text, asked) {
                    parts.add(text, quote.source);
                }
            };
            for action in parse_actions(raw).0 {
                match action {
                    Action::Reply { messages, .. } => {
                        for m in messages {
                            save(&m);
                        }
                    }
                    Action::Recall {
                        about: Some(topic), ..
                    } => save(&topic),
                    _ => {}
                }
            }
        }
        parts
    }

    fn quoted<'a>(quotes: &'a [Self], text: &str, asked: &str) -> impl Iterator<Item = &'a Self> {
        let said = (!quotes.is_empty() && !text.is_empty()).then(|| quotes_message(text, asked));
        quotes
            .iter()
            .filter(move |q| said.as_ref().is_some_and(|mentions| mentions(&q.text)))
    }

    /// 近期摘录和真正投递使用同一套引用判断。
    pub fn references<'a>(
        quotes: &'a [Self],
        text: &str,
        asked: &str,
    ) -> impl Iterator<Item = &'a Self> {
        Self::quoted(quotes, text, asked).filter(|q| !q.withdrawn())
    }

    pub fn mentioned<'a>(
        quotes: &'a [Self],
        text: &str,
        asked: &str,
    ) -> impl Iterator<Item = &'a Revision> {
        Self::references(quotes, text, asked).map(|q| &q.kept)
    }

    /// 这段话提到了已经删掉的内容。
    pub fn leaked(quotes: &[Self], text: &str, asked: &str) -> bool {
        let mut gone = quotes.iter().filter(|q| q.withdrawn()).peekable();
        if text.is_empty() || gone.peek().is_none() {
            return false;
        }
        let mentions = quotes_message(text, asked);
        gone.any(|q| mentions(&q.text))
    }
}

/// 一个频道的内容让不让别处看，只取决于这几项。那边开不开看图、搜索都无关。
const READS: [&str; 5] = ["enabled", "dm", "dm_memory", "cross_server", "share_memory"];
type Reads = [Option<bool>; READS.len()];

#[derive(Default)]
struct Watch {
    all: Rc<()>,
    context: Context,
    granted: Reads,
    shares: bool,
    messages: HashMap<u64, Rc<()>>,
}

/// 只登记这一轮实际读到的内容：别的频道的哪几条消息、谁的私信记忆。别处的改动不影响正在进行的回复。
/// 来源频道即使没有活跃队列，撤回仍能阻止投递。
#[derive(Default)]
pub(super) struct Sources {
    channels: std::cell::RefCell<HashMap<u64, Watch>>,
    people: std::cell::RefCell<HashMap<u64, Rc<()>>>,
}

impl Sources {
    /// 只从当前实际读到的片段恢复依赖。历史已修改或被删的部分不参与。
    pub fn restore(
        &self,
        parts: &Fragments,
        content: &serde_json::Value,
        assistant: bool,
    ) -> Vec<Quote> {
        let mut out = Vec::new();
        let mut add = |part: &str, text: &str, line| {
            for &source in parts.sources(part, line) {
                out.push(Quote {
                    source,
                    kept: self.watch_message(source.0, source.1),
                    text: text.to_owned(),
                });
            }
        };
        if assistant {
            for action in parse_actions(content.as_str().unwrap_or_default()).0 {
                match action {
                    Action::Reply { messages, .. } => {
                        for m in messages {
                            add(&m, &m, None);
                        }
                    }
                    Action::Recall {
                        about: Some(topic), ..
                    } => add(&topic, &topic, None),
                    _ => {}
                }
            }
        } else {
            for (n, line) in text_lines(content).enumerate() {
                add(
                    line,
                    line.split_once('：').map_or(line, |(_, text)| text),
                    Some(n),
                );
            }
        }
        out
    }

    fn watch(&self, channel: u64, context: Context, granted: Reads, shares: bool) -> Revision {
        let mut all = self.channels.borrow_mut();
        let entry = all.entry(channel).or_default();
        entry.context = context;
        entry.granted = granted;
        entry.shares = shares;
        Revision(Rc::downgrade(&entry.all))
    }

    /// 让模型看了别的频道的这条消息。它被删掉时失效，只是改了字不算。
    pub fn watch_message(&self, channel: u64, mid: u64) -> Revision {
        let mut all = self.channels.borrow_mut();
        let watch = all.entry(channel).or_default();
        Revision::of(watch.messages.entry(mid).or_default())
    }

    /// 附上了某人的私信记忆。本人撤回时失效。
    pub fn watch_person(&self, user: u64) -> Revision {
        Revision(Rc::downgrade(
            self.people.borrow_mut().entry(user).or_default(),
        ))
    }

    /// 这个频道的内容不再让别处看。它的消息并没有删，不能当成撤回。
    pub fn invalidate(&mut self, channel: u64) {
        if let Some(watch) = self.channels.get_mut().get_mut(&channel) {
            watch.all = Rc::default();
        }
    }

    /// 换了分类：之后按那边的设置判断让不让看。
    pub fn relocate(&mut self, channel: u64, context: Context) {
        if let Some(watch) = self.channels.get_mut().get_mut(&channel) {
            watch.context = context;
        }
    }

    /// 私信里说过的话全部收回：本人要求保密，或者换了服务器。
    pub fn forget(&mut self, channel: u64) {
        self.channels.get_mut().remove(&channel);
    }

    pub fn withdraw(&mut self, channel: u64, ids: &[u64]) {
        if let Some(watch) = self.channels.get_mut().get_mut(&channel) {
            for id in ids {
                watch.messages.remove(id);
            }
        }
    }

    pub fn forget_person(&mut self, user: u64) {
        self.people.get_mut().remove(&user);
    }

    pub fn prune(&mut self) {
        self.channels.get_mut().retain(|_, watch| {
            watch.messages.retain(|_, t| Rc::weak_count(t) != 0);
            Rc::weak_count(&watch.all) != 0 || !watch.messages.is_empty()
        });
        self.people
            .get_mut()
            .retain(|_, token| Rc::weak_count(token) != 0);
    }
}

pub(super) struct Access {
    pub key: i64,
    pub settings: Revision,
    rights: Rights,
    members: Vec<(i64, i64, u64)>,
}

impl Access {
    pub fn cross_server(&self) -> bool {
        RIGHTS
            .into_iter()
            .zip(self.rights)
            .any(|(key, on)| key == "cross_server" && on == Some(true))
    }

    /// 只比较这个频道实际生效的设置。别的服务器改了什么不算。
    pub fn same(&self, other: &Self) -> bool {
        self.rights == other.rights && self.same_record(other)
    }

    /// 摘要只依赖这份记录归谁共用，不受开关影响。
    pub fn same_record(&self, other: &Self) -> bool {
        self.key == other.key && self.members == other.members
    }
}

impl<'a> Engine<'a> {
    // 发送前也检查当前频道的实际设置。开关收紧过一次，这一批的旧授权就不再恢复。
    pub(super) fn dm_revoked(&self, room: Room, batch: &super::channel::Batch) -> bool {
        let enabled = |key| {
            self.settings
                .get(key, room.context())
                .and_then(|v| v.as_bool())
                == Some(true)
        };
        if !enabled("dm_memory") || batch.cross_server && !enabled("cross_server") {
            batch.dm_revoked.set(true);
        }
        batch.dm_revoked.get()
    }

    /// 读到了这个频道的内容。它变成私密、关掉共享、清空记录时，还没发出的回复作废。
    pub(super) fn watch_source(&self, channel: u64, context: Context) -> Revision {
        self.sources.watch(
            channel,
            context,
            self.reads(context),
            self.shares_out(channel),
        )
    }

    fn reads(&self, context: Context) -> Reads {
        READS.map(|key| self.settings.get(key, context).and_then(|v| v.as_bool()))
    }

    /// 设置改过以后，只让实际生效的值变了的来源频道作废。
    pub(super) fn refresh_sources(&mut self) {
        let stale = self
            .sources
            .channels
            .borrow()
            .iter()
            .filter(|&(&id, watch)| {
                // 仅监听连通历史中的消息时没有登记额外的频道共享权限。
                Rc::weak_count(&watch.all) != 0
                    && (watch.granted != self.reads(watch.context)
                        || watch.shares != self.shares_out(id))
            })
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        for id in stale {
            self.sources.invalidate(id);
        }
    }

    pub(crate) fn invalidate_dm_preferences(&mut self, user: u64) {
        for st in self
            .channels
            .values_mut()
            .filter(|st| st.room.dm == Some(user))
        {
            st.invalidate();
            self.maintenance.pause(st.room.id);
        }
    }

    pub(super) fn access(&self, room: Room) -> Result<Access> {
        let cid = sql_id(room.id)?;
        let key = self.store.conversation_key(cid)?;
        let mut members = Vec::new();
        let channels = if key < 0 {
            self.store.sync_members(key)?
        } else {
            vec![cid]
        };
        for c in channels {
            let g = if cid == c {
                sql_id(room.guild)?
            } else {
                self.store.sync_place(c)?.ok_or(Error::InvalidQuery)?.0
            };
            members.push((c, self.store.memory_scope(g)?, self.store.group_epoch(g)));
        }
        Ok(Access {
            key,
            settings: Revision(self.settings.watch(room.context())),
            rights: self.settings.rights(room.context()),
            members,
        })
    }

    fn stores(&self) -> Result<(&'a CardStore, &'a MemoryStore)> {
        self.cards.zip(self.memory).ok_or(Error::InvalidQuery)
    }

    fn groups_changed(&mut self, guilds: &[i64]) {
        self.checked_privacy = None;
        for (&id, (place, _)) in &self.places {
            if guilds.contains(&(place.guild_id as i64)) {
                self.sources.invalidate(id);
            }
        }
        for st in self.channels.values_mut() {
            if guilds.contains(&(st.room.guild as i64)) {
                st.invalidate();
                st.forget_context();
                self.maintenance.pause(st.room.id);
            }
        }
    }

    pub fn link_guilds(&mut self, a: i64, b: i64, at: f64) -> Result<groups::Linked, GroupError> {
        let (cards, mem) = self.stores()?;
        self.refresh_privacy(at)?;
        let result = groups::link(self.store, cards, mem, a, b, at)?;
        self.groups_changed(&result.members);
        self.refresh_privacy(at)?;
        Ok(result)
    }

    pub fn unlink_guild(&mut self, guild: i64, at: f64) -> Result<groups::Unlinked, GroupError> {
        let (cards, mem) = self.stores()?;
        self.refresh_privacy(at)?;
        let group = self
            .store
            .group_of(guild)?
            .ok_or_else(|| GroupError::Invalid("该服务器未加入组".into()))?;
        self.groups_changed(&self.store.group_members(group)?);
        let result = groups::unlink_pending(self.store, cards, mem, guild, at)?;
        self.refresh_privacy(at)?;
        Ok(result)
    }

    /// 设置变更后的第一轮和启动恢复使用同一入口。即使撤回中途失败，也不会读取未清理的历史。
    pub fn refresh_privacy(&mut self, at: f64) -> Result<()> {
        let revision = Revision::of(&self.settings.privacy_revision);
        if self.checked_privacy.as_ref() == Some(&revision) {
            return Ok(());
        }
        self.refresh_sources();
        for st in self.channels.values() {
            if let Some(batch) = st.busy.upgrade() {
                self.dm_revoked(st.room, &batch);
            }
        }
        if !self.store.leaving()?.is_empty() {
            let (cards, mem) = self.stores()?;
            self.store.recover_storage(cards, mem, self.cfg, at)?;
        }
        let mut stale = Vec::new();
        let mut public = HashMap::new();
        for row in self.store.dm_memory_turns(None, None)? {
            let (turn, cid, user, name) = &row;
            let mut valid = if let Some(guild) = self.store.record_guild(*cid)? {
                let context = self
                    .channels
                    .get(&(*cid as u64))
                    .map(|st| st.room.context())
                    .or_else(|| {
                        let id = *cid as u64;
                        let (place, _) = self.places.get(&id)?;
                        (!place.dm && place.guild_id == guild as u64)
                            .then(|| Room::from_place(id, place).context())
                    })
                    .unwrap_or(Context {
                        guild_id: Some(guild as u64),
                        channel_id: Some(*cid as u64),
                        ..Default::default()
                    });
                let enabled =
                    |key| self.settings.get(key, context).and_then(|v| v.as_bool()) == Some(true);
                let local = match self.store.dm_home(*user)? {
                    Some((g, _)) => {
                        self.store.memory_scope(g)? == self.store.memory_scope(guild)?
                    }
                    None => false,
                };
                enabled("dm_memory") && (local || enabled("cross_server"))
            } else {
                false
            };
            if valid && let Some(memory) = self.memory {
                if let std::collections::hash_map::Entry::Vacant(slot) = public.entry(*user) {
                    slot.insert(
                        memory
                            .dm_entries(*user)?
                            .into_iter()
                            .filter(|m| !m.sensitive)
                            .map(|m| neutralize(&one_line(&m.text, 300)))
                            .collect::<BTreeSet<_>>(),
                    );
                }
                valid = self
                    .store
                    .turn_content(*turn)?
                    .is_some_and(|v| still_public(&v, name, &public[user]));
            }
            if !valid {
                stale.push(row);
            }
        }
        self.strip_attached(stale)?;
        self.checked_privacy = Some(revision);
        Ok(())
    }

    fn strip_attached(&mut self, rows: Vec<(i64, i64, i64, String)>) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut affected = BTreeSet::new();
        let tx = self.store.connection().unchecked_transaction()?;
        let mut changed = 0;
        for (turn, cid, user, name) in rows {
            affected.insert(cid);
            affected.insert(self.store.conversation_key(cid)?);
            if let Some(content) = self.store.turn_content(turn)? {
                let clean = drop_dm_memory(&content, &name);
                if clean != content {
                    self.store.update_turn(turn, &clean)?;
                    changed += 1;
                }
            }
            tx.execute(
                "DELETE FROM dm_memory_attached WHERE turn_id=? AND user_id=?",
                [turn, user],
            )?;
        }
        tx.commit()?;
        for key in affected {
            let members = if key < 0 {
                self.store.sync_members(key)?
            } else {
                vec![key]
            };
            // 正在进行的一轮在交回结果时会核对附过的记忆，用到了被撤回的才重来。
            for cid in members {
                if let Some(st) = self.channels.get_mut(&(cid as u64)) {
                    st.forget_context();
                }
            }
        }
        Ok(changed)
    }

    /// 撤回一人、一服或二者交集。只删附加的私信片段，保留公开发言。
    pub fn withdraw_dm_memory(&mut self, user: Option<i64>, guild: Option<i64>) -> Result<usize> {
        let rows = self.store.dm_memory_turns(user, guild)?;
        if let Some(uid) = user {
            self.sources.forget_person(uid as u64);
            self.recent.forget_dm(uid as u64);
        } else {
            for (_, _, uid, _) in &rows {
                self.sources.forget_person(*uid as u64);
            }
        }
        let result = self.strip_attached(rows);
        if result.is_err() {
            self.checked_privacy = None;
        }
        result
    }

    pub fn share_dm_memory(&mut self, user: i64, no: i64, name: Option<&str>) -> Result<bool> {
        let (_, memory) = self.stores()?;
        let changed = memory.dm_share(user, no, name)?;
        if changed && name.is_none() {
            self.sources.forget_person(user as u64);
        }
        Ok(changed)
    }

    // 先撤回再更新独立记忆库，两个库之间发生故障时最多需要下轮重新附加。
    pub fn edit_dm_memory(
        &mut self,
        user: i64,
        no: i64,
        text: Option<&str>,
        sensitive: Option<bool>,
        at: f64,
    ) -> Result<bool> {
        let (_, memory) = self.stores()?;
        if memory.dm_get(user, no)?.is_none() {
            return Ok(false);
        }
        self.withdraw_dm_memory(Some(user), None)?;
        memory.dm_edit(user, no, text, sensitive, "user", at)
    }
    pub fn delete_dm_memory(&mut self, user: i64, no: i64) -> Result<bool> {
        let (_, memory) = self.stores()?;
        if memory.dm_get(user, no)?.is_none() {
            return Ok(false);
        }
        self.withdraw_dm_memory(Some(user), None)?;
        memory.dm_delete(user, no)
    }
    pub fn clear_dm_memory(&mut self, user: i64, at: f64) -> Result<usize> {
        let (_, memory) = self.stores()?;
        self.withdraw_dm_memory(Some(user), None)?;
        memory.dm_clear(user, at)
    }
}
