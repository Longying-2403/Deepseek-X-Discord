//! 授权变化和记忆撤回。先清理历史，成功后才允许使用新范围。
use super::{
    Engine,
    channel::{Room, sql_id},
};
use crate::{
    prompts::{DM_MEMORY_HEAD, format_prompt},
    render::{content_text, drop_dm_memory, neutralize},
    settings::Context,
    store::{
        CardStore, MemoryStore,
        groups::{self, GroupError},
    },
    textutil::one_line,
};
use rusqlite::{Error, Result};
use std::collections::{BTreeSet, HashMap};
use std::rc::{Rc, Weak};

// 两库提交之间若进程退出，重启时按当前授权逐行复核附加块，不依赖退出时的内存缓存。
fn still_public(content: &serde_json::Value, name: &str, allowed: &BTreeSet<String>) -> bool {
    let head = format_prompt(DM_MEMORY_HEAD, &[("name", name)]);
    let text = content_text(content);
    let mut found = false;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line != head {
            continue;
        }
        let mut closed = false;
        while let Some(line) = lines.next_if(|s| s.starts_with("  ")) {
            let entry = &line[2..];
            if lines.peek().is_none_or(|s| !s.starts_with("  ")) {
                let Some(last) = entry.strip_suffix('）') else {
                    return false;
                };
                if !allowed.contains(last) {
                    return false;
                }
                closed = true;
            } else if !allowed.contains(entry) {
                return false;
            }
        }
        if !closed {
            return false;
        }
        found = true;
    }
    found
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
    pub(super) fn live(&self) -> bool {
        self.0.strong_count() != 0
    }
}

/// 只登记实际读到的跨频道内容。来源频道即使没有活跃队列，撤回仍能阻止投递。
#[derive(Default)]
pub(super) struct Sources(std::cell::RefCell<HashMap<u64, Rc<()>>>);

impl Sources {
    pub fn watch(&self, channel: u64) -> Revision {
        Revision(Rc::downgrade(
            self.0.borrow_mut().entry(channel).or_default(),
        ))
    }

    pub fn invalidate(&mut self, channel: u64) {
        self.0.get_mut().remove(&channel);
    }

    pub fn prune(&mut self) {
        self.0.get_mut().retain(|_, rev| Rc::weak_count(rev) != 0);
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Access {
    pub key: i64,
    pub epoch: Revision,
    pub settings: Revision,
    members: Vec<(i64, i64, u64)>,
}

impl<'a> Engine<'a> {
    pub(super) fn invalidate_access(&mut self) {
        self.epoch = Rc::new(());
    }

    pub(crate) fn invalidate_dm_preferences(&mut self, user: u64) {
        for st in self
            .channels
            .values_mut()
            .filter(|st| st.room.dm == Some(user))
        {
            st.invalidate();
            self.maintenance.invalidate(st.room.id);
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
            epoch: Revision(Rc::downgrade(&self.epoch)),
            settings: Revision(Rc::downgrade(&self.settings.privacy_revision)),
            members,
        })
    }

    fn stores(&self) -> Result<(&'a CardStore, &'a MemoryStore)> {
        self.cards.zip(self.memory).ok_or(Error::InvalidQuery)
    }

    fn groups_changed(&mut self, guilds: &[i64]) {
        self.invalidate_access();
        self.checked_privacy = None;
        for st in self.channels.values_mut() {
            if guilds.contains(&(st.room.guild as i64)) {
                st.invalidate();
                st.forget_context();
                self.maintenance.invalidate(st.room.id);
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
        let revision = Revision(Rc::downgrade(&self.settings.privacy_revision));
        if self.checked_privacy.as_ref() == Some(&revision) {
            return Ok(());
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
        self.invalidate_access();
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
            for cid in members {
                self.maintenance.invalidate(cid as u64);
                if let Some(st) = self.channels.get_mut(&(cid as u64)) {
                    st.invalidate();
                    st.forget_context();
                }
            }
        }
        Ok(changed)
    }

    /// 撤回一人、一服或二者交集。只删附加的私信片段，保留公开发言。
    pub fn withdraw_dm_memory(&mut self, user: Option<i64>, guild: Option<i64>) -> Result<usize> {
        // 共享给模型的系统提示词不写附件索引，也可能有尚未发出的回复。
        self.invalidate_access();
        let rows = self.store.dm_memory_turns(user, guild)?;
        if let Some(uid) = user {
            self.recent.forget_dm(uid as u64);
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
        if changed {
            self.invalidate_access();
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
