//! 服务器组的三库操作。每一步先持久化，再推进组成员关系，重启时可按当前进度继续。
//! 先完成旧模式下未结束的退出和合并，之后才允许切换共享人设卡。

use super::{
    CardStore, MemoryStore, Store,
    cards::{GroupCards, ShareChange},
};
use rusqlite::{Connection, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
pub enum GroupError {
    Invalid(String),
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for GroupError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Database(value)
    }
}

impl std::fmt::Display for GroupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Database(_) => f.write_str("服务器组读写失败。"),
        }
    }
}

impl std::error::Error for GroupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(_) => None,
            Self::Database(error) => Some(error),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct LinkPlan {
    pub joining: i64,
    pub base: i64,
    pub group_id: Option<i64>,
    pub members: Vec<i64>,
    pub memories_added: usize,
    pub memory_total: usize,
    pub cards_kept: usize,
    pub cards_deleted: usize,
    pub renumbered: bool,
}

impl LinkPlan {
    /// 确认前重新预览，防止目标服务器在等待期间换了组。
    pub fn key(&self) -> (i64, i64, Option<i64>) {
        (self.joining, self.base, self.group_id)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Linked {
    pub group_id: i64,
    pub joining: i64,
    pub members: Vec<i64>,
    pub created: bool,
    pub cards_moved: usize,
    pub cards_kept: usize,
    pub memories_added: usize,
    pub memory_total: usize,
    pub renumbered: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct UnlinkPlan {
    pub group_id: i64,
    pub rest: Vec<i64>,
    pub cards_taken: usize,
    pub cards_moved_out: usize,
    pub memories: usize,
}

impl UnlinkPlan {
    pub fn key(&self) -> (i64, &[i64]) {
        (self.group_id, &self.rest)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Unlinked {
    pub group_id: i64,
    pub left: i64,
    pub members: Vec<i64>,
    pub dissolved: Option<i64>,
    pub cards_copied: usize,
    pub memories_copied: usize,
    pub cards_moved_out: usize,
}

pub fn group_name(group_id: i64) -> String {
    format!("组 {}", -i128::from(group_id))
}

// 逐个保存并复原连接的同步等级。启用中途失败或闭包 panic 时也得复原先前的连接。
struct SyncLevels<'a>(Vec<(&'a Connection, i64)>);

impl SyncLevels<'_> {
    fn restore(&mut self) -> Result<()> {
        let mut result = Ok(());
        while let Some((db, level)) = self.0.pop() {
            result = result.and(db.pragma_update(None, "synchronous", level));
        }
        result
    }
}

impl Drop for SyncLevels<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// 跨库操作由多个独立事务组成，必须保证每次提交都已落盘。允许嵌套。
pub fn durable<T>(dbs: &[&Connection], operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let mut levels = SyncLevels(Vec::with_capacity(dbs.len()));
    for &db in dbs {
        let before: i64 = db.pragma_query_value(None, "synchronous", |row| row.get(0))?;
        if before != 2 {
            db.pragma_update(None, "synchronous", "FULL")?;
            levels.0.push((db, before));
        }
    }
    let value = operation()?;
    levels.restore()?;
    Ok(value)
}

fn alive_groups(store: &Store) -> Result<BTreeSet<i64>> {
    let mut result: BTreeSet<_> = store
        .groups()?
        .into_iter()
        .map(|(group, _)| group)
        .collect();
    result.extend(store.leaving()?.into_iter().map(|(_, group)| group));
    Ok(result)
}

/// 部分恢复备份时，旧组可能只存在于卡库或记忆库。仅报告，避免删掉唯一副本。
pub fn leftovers(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
) -> Result<BTreeMap<i64, (usize, usize)>> {
    let alive = alive_groups(store)?;
    let mut orphaned = BTreeMap::new();
    for (group, count) in cards.group_scopes()? {
        if count > 0 && !alive.contains(&group) {
            orphaned.insert(group, (count, 0));
        }
    }
    for (group, count) in memory.group_scopes()? {
        if count > 0 && !alive.contains(&group) {
            orphaned.entry(group).or_default().1 = count;
        }
    }
    Ok(orphaned)
}

pub fn plan_link(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
    other_id: i64,
) -> Result<LinkPlan, GroupError> {
    if guild_id <= 0 || other_id <= 0 {
        return Err(GroupError::Invalid("服务器 ID 必须为正数。".into()));
    }
    if guild_id == other_id {
        return Err(GroupError::Invalid("两个是同一个服务器。".into()));
    }
    if store
        .leaving()?
        .iter()
        .any(|&(guild, _)| guild == guild_id || guild == other_id)
    {
        return Err(GroupError::Invalid("有一个服务器上次退出组还没做完：再执行一次命令（比如 `/dsowner 服务器组 查看`）就会接着做完。".into()));
    }
    let (joining, base, group_id) = match (store.group_of(guild_id)?, store.group_of(other_id)?) {
        (Some(mine), Some(theirs)) if mine == theirs => {
            return Err(GroupError::Invalid(format!(
                "这两个服务器已经在同一组里了（{}）。",
                group_name(mine)
            )));
        }
        (Some(mine), Some(theirs)) => {
            return Err(GroupError::Invalid(format!(
                "这两个服务器各在一个组里（{}、{}）：先让其中一个退出它的组，再连。",
                group_name(mine),
                group_name(theirs)
            )));
        }
        (Some(mine), None) => (other_id, guild_id, Some(mine)),
        (None, theirs) => (guild_id, other_id, theirs),
    };
    let members = match group_id {
        Some(group) => store.group_members(group)?,
        None => vec![base],
    };
    let target = group_id.unwrap_or(base);
    let (memories_added, memory_total) = memory.merge_preview(joining, target)?;
    let (both, cards_deleted) = cards.for_groups()?.overlap_parts(joining, target)?;
    Ok(LinkPlan {
        joining,
        base,
        group_id,
        members,
        memories_added,
        memory_total,
        cards_kept: both + cards_deleted,
        cards_deleted,
        renumbered: memories_added > 0 && !memory.keeps_numbers(target)?,
    })
}

fn members_except(store: &Store, group: i64, except: i64) -> Result<Vec<i64>> {
    Ok(store
        .group_members(group)?
        .into_iter()
        .filter(|&guild| guild != except)
        .collect())
}

/// 仍有其他服务器的组只带走在本服出现过的人的卡。只在本服出现的卡还要从组里拿掉。
fn leaver_cards(
    cards: GroupCards<'_>,
    group: i64,
    guild: i64,
    rest: &[i64],
) -> Result<(BTreeSet<i64>, BTreeSet<i64>)> {
    let mut taken = cards.users(group)?;
    if rest.is_empty() {
        return Ok((taken, BTreeSet::new()));
    }
    let seen = cards.seen_in(group)?;
    taken.retain(|user| seen.get(user).is_some_and(|guilds| guilds.contains(&guild)));
    let only = taken
        .iter()
        .copied()
        .filter(|user| !rest.iter().any(|other| seen[user].contains(other)))
        .collect();
    Ok((taken, only))
}

fn current_group(store: &Store, guild: i64) -> Result<i64, GroupError> {
    store
        .group_of(guild)?
        .ok_or_else(|| GroupError::Invalid("这个服务器不在任何组里。".into()))
}

pub fn plan_unlink(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
) -> Result<UnlinkPlan, GroupError> {
    let group_id = current_group(store, guild_id)?;
    GroupOps::new(store, cards, memory)?
        .preview_leave(group_id, guild_id)
        .map_err(Into::into)
}

struct GroupOps<'a> {
    store: &'a Store,
    cards: GroupCards<'a>,
    memory: &'a MemoryStore,
}

#[derive(Clone, Copy)]
enum LeaveAck {
    Immediate,
    AfterCleanup,
}

impl<'a> GroupOps<'a> {
    fn new(store: &'a Store, cards: &'a CardStore, memory: &'a MemoryStore) -> Result<Self> {
        Ok(Self {
            store,
            cards: cards.for_groups()?,
            memory,
        })
    }

    fn durable<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        durable(
            &[
                self.store.connection(),
                self.cards.connection(),
                self.memory.connection(),
            ],
            operation,
        )
    }

    fn preview_leave(&self, group_id: i64, guild_id: i64) -> Result<UnlinkPlan> {
        let rest = members_except(self.store, group_id, guild_id)?;
        let (taken, only) = leaver_cards(self.cards, group_id, guild_id, &rest)?;
        Ok(UnlinkPlan {
            group_id,
            rest,
            cards_taken: taken.len(),
            cards_moved_out: only.len(),
            memories: self.memory.count(group_id)?,
        })
    }

    fn merge(
        &self,
        guild: i64,
        group: i64,
        now: f64,
        members: Option<&[i64]>,
    ) -> Result<(usize, usize, usize)> {
        let (moved, kept) = self.cards.merge_scope(guild, group, now)?;
        let added = self.memory.merge_scope(guild, group, members)?;
        Ok((moved, kept, added))
    }

    /// 正在退出的服务器可能拿到一半副本，不能把它的副本再合回组里。
    /// 只连上一个成员又中断时，暂时保留已知的原始来源，待下一次重新连组。
    fn sweep(&self, group: i64, now: f64, coming: Option<i64>) -> Result<()> {
        let leaving: BTreeSet<_> = self
            .store
            .leaving()?
            .into_iter()
            .map(|(guild, _)| guild)
            .collect();
        let mut members = self.store.group_members(group)?;
        let count = members.len();
        members.extend(coming);
        let origins = (coming.is_some() || count != 1).then_some(members.as_slice());
        for &guild in &members[..count] {
            if !leaving.contains(&guild) {
                self.merge(guild, group, now, origins)?;
            }
        }
        Ok(())
    }

    fn finish_leaving(&self, pending: Vec<(i64, i64)>, ack: LeaveAck) -> Result<Vec<(i64, i64)>> {
        let mut done = Vec::new();
        for (guild, group) in pending {
            match self.store.group_of(guild)? {
                Some(current) if current != group => {
                    // 残留的旧标记不能影响已经加入的新组。
                    self.store.done_leaving(guild)?;
                    continue;
                }
                Some(_) => {
                    // 副本尚未生效，重新复制最新数据，防止恢复期间已删的内容重新出现。
                    let rest = members_except(self.store, group, guild)?;
                    let (taken, _) = leaver_cards(self.cards, group, guild, &rest)?;
                    self.cards.copy_scope(group, guild, Some(&taken))?;
                    self.memory.copy_scope(group, guild)?;
                    self.store.unmap(guild)?;
                }
                // 已切换至独立副本，不能覆盖退组后新写的内容。
                None => {}
            }
            let rest = self.store.group_members(group)?;
            let (_, only) = leaver_cards(self.cards, group, guild, &rest)?;
            self.cards.drop_users(group, &only)?;
            self.cards.forget_seen_in(group, guild)?;
            if rest.is_empty() {
                self.cards.drop_scope(group)?;
                self.memory.drop_scope(group)?;
            }
            if matches!(ack, LeaveAck::Immediate) {
                self.store.done_leaving(guild)?;
            }
            done.push((guild, group));
        }
        Ok(done)
    }

    fn recover(&self, now: f64, ack: LeaveAck) -> Result<Vec<(i64, i64)>> {
        let mut done = self.finish_leaving(self.store.leaving()?, ack)?;
        let mut dissolving = Vec::new();
        for (group, members) in self.store.groups()? {
            // 第一轮已复制的成员已解除映射，不在剩余成员中，不会把它的副本扫回去。
            self.sweep(group, now, None)?;
            if let [last] = *members {
                self.store.start_leaving(last, now)?;
                dissolving.push((last, group));
            }
        }
        // 第二轮只处理刚标记的孤组，不能再次处理等候清理的第一轮退出。
        done.extend(self.finish_leaving(dissolving, ack)?);
        Ok(done)
    }
}

/// 先写入组成员关系。若卡或记忆的合并失败，下一次恢复会按成员关系继续。
pub fn link(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
    other_id: i64,
    now: f64,
) -> Result<Linked, GroupError> {
    let plan = plan_link(store, cards, memory, guild_id, other_id)?;
    let ops = GroupOps::new(store, cards, memory)?;
    Ok(ops.durable(|| {
        let group_id = if let Some(group) = plan.group_id {
            group
        } else {
            let lowest = cards.lowest_scope()?.min(memory.lowest_scope()?);
            let group = store.new_group_id(lowest)?;
            store.join_group(plan.base, group, now)?;
            ops.merge(plan.base, group, now, Some(&[plan.base, plan.joining]))?;
            group
        };
        ops.sweep(group_id, now, Some(plan.joining))?;
        let renumbered = !memory.keeps_numbers(group_id)?;
        store.join_group(plan.joining, group_id, now)?;
        let members = store.group_members(group_id)?;
        let (cards_moved, cards_kept, memories_added) =
            ops.merge(plan.joining, group_id, now, Some(&members))?;
        Ok(Linked {
            group_id,
            joining: plan.joining,
            members,
            created: plan.group_id.is_none(),
            cards_moved,
            cards_kept,
            memories_added,
            memory_total: memory.count(group_id)?,
            renumbered: renumbered && memories_added > 0,
        })
    })?)
}

pub fn unlink(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
    now: f64,
) -> Result<Unlinked, GroupError> {
    unlink_inner(store, cards, memory, guild_id, now, LeaveAck::Immediate)
}

/// 引擎在清理旧频道记录后才确认退组。中间中断时 recover_storage 会接着做。
pub(crate) fn unlink_pending(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
    now: f64,
) -> Result<Unlinked, GroupError> {
    unlink_inner(store, cards, memory, guild_id, now, LeaveAck::AfterCleanup)
}

fn unlink_inner(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    guild_id: i64,
    now: f64,
    ack: LeaveAck,
) -> Result<Unlinked, GroupError> {
    let group_id = current_group(store, guild_id)?;
    let ops = GroupOps::new(store, cards, memory)?;
    Ok(ops.durable(|| {
        ops.sweep(group_id, now, None)?;
        let plan = ops.preview_leave(group_id, guild_id)?;
        store.start_leaving(guild_id, now)?;
        let dissolved = if let [last] = *plan.rest {
            store.start_leaving(last, now)?;
            Some(last)
        } else {
            None
        };
        ops.finish_leaving(store.leaving()?, ack)?;
        Ok(Unlinked {
            group_id,
            left: guild_id,
            members: if dissolved.is_some() {
                Vec::new()
            } else {
                plan.rest
            },
            dissolved,
            cards_copied: plan.cards_taken,
            memories_copied: plan.memories,
            cards_moved_out: plan.cards_moved_out,
        })
    })?)
}

/// 先处理退出，再合并未迁移完的成员，最后解散只剩一个成员的组。
pub fn recover(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    now: f64,
) -> Result<Vec<(i64, i64)>> {
    let ops = GroupOps::new(store, cards, memory)?;
    ops.durable(|| ops.recover(now, LeaveAck::Immediate))
}

pub struct Startup {
    pub recovered: Vec<(i64, i64)>,
    pub leftovers: BTreeMap<i64, (usize, usize)>,
    pub change: Option<ShareChange>,
}

/// 按卡库当前模式恢复，成功后才切换到配置指定的模式。调用方负责清理连通频道历史。
pub fn start_groups(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    shared_cards: bool,
    now: f64,
) -> Result<Startup> {
    start_with_cleanup(store, cards, memory, shared_cards, now, |_| Ok(()))
}

/// 退组记录先按原有共享规则撤回，清理失败时保留原来的共享模式。
pub(super) fn start_with_cleanup(
    store: &Store,
    cards: &CardStore,
    memory: &MemoryStore,
    shared_cards: bool,
    now: f64,
    cleanup: impl FnOnce(&[(i64, i64)]) -> Result<()>,
) -> Result<Startup> {
    let ops = GroupOps::new(store, cards, memory)?;
    let recovered = ops.durable(|| {
        // 即使复制和解绑都已完成，也保留退出标记，直到历史清理已落盘。
        // 若在这之前断电，下次会跳过复制并重试清理。所有标记在同一事务中确认。
        let done = ops.recover(now, LeaveAck::AfterCleanup)?;
        cleanup(&done)?;
        if !done.is_empty() {
            let tx = store.connection().unchecked_transaction()?;
            for &(guild, _) in &done {
                store.done_leaving(guild)?;
            }
            tx.commit()?;
        }
        Ok(done)
    })?;
    let leftovers = leftovers(store, cards, memory)?;
    let alive = alive_groups(store)?;
    let change = durable(&[cards.connection()], || {
        cards.set_shared(shared_cards, |guild| store.memory_scope(guild), &alive, now)
    })?;
    Ok(Startup {
        recovered,
        leftovers,
        change,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_history_cleanup_prevents_switch_to_shared_cards() -> Result<()> {
        let store = Store::in_memory()?;
        let cards = CardStore::in_memory()?;
        let memory = MemoryStore::in_memory()?;
        let group = store.new_group_id(0)?;
        store.join_group(1, group, 1.)?;
        let result = start_with_cleanup(&store, &cards, &memory, true, 2., |recovered| {
            assert_eq!(recovered, &[(1, group)]);
            assert!(store.groups()?.is_empty());
            assert!(!cards.shared()?);
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(matches!(result, Err(rusqlite::Error::InvalidQuery)));
        assert!(!cards.shared()?);
        assert_eq!(store.leaving()?, [(1, group)]);
        Ok(())
    }

    #[test]
    fn failed_cleanup_and_interrupted_ack_retry_after_reopening_all_three_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let open = || -> Result<_> {
            Ok((
                Store::open(&dir.path().join("chat.sqlite3"))?,
                CardStore::open(&dir.path().join("cards.sqlite3"))?,
                MemoryStore::open(&dir.path().join("memory.sqlite3"))?,
            ))
        };
        let group = {
            let (s, c, m) = open()?;
            let group = link(&s, &c, &m, 1, 2, 1.)?.group_id;
            m.add(group, "旧记录", "chat", 2., Some(1))?;
            s.start_leaving(1, 3.)?;
            // 第一轮处理 1，第二轮处理孤组里的 2。清理时两服都已独立。
            let result = start_with_cleanup(&s, &c, &m, true, 4., |done| {
                assert_eq!(done, &[(1, group), (2, group)]);
                assert!(s.groups()?.is_empty());
                assert_eq!(s.leaving()?, done);
                Err(rusqlite::Error::InvalidQuery)
            });
            assert!(result.is_err());
            assert!(!c.shared()?);
            m.add(1, "退出后独立写入", "command", 5., None)?;
            group
        };
        let pending = [(1, group), (2, group)];
        {
            let (s, c, m) = open()?;
            assert_eq!(s.leaving()?, pending);
            s.connection().execute_batch(
                "CREATE TEMP TRIGGER fail_ack BEFORE DELETE ON server_group_leaving
                 WHEN OLD.guild_id = 2 BEGIN SELECT RAISE(ABORT, 'test'); END",
            )?;
            let result = start_with_cleanup(&s, &c, &m, true, 6., |done| {
                assert_eq!(done, &pending);
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(s.leaving()?, pending);
            assert!(!c.shared()?);
        }
        let (s, c, m) = open()?;
        let result = start_with_cleanup(&s, &c, &m, true, 7., |done| {
            assert_eq!(done, &pending);
            assert!(!c.shared()?);
            Ok(())
        })?;
        assert_eq!(result.recovered, pending);
        assert!(c.shared()?);
        assert!(s.leaving()?.is_empty());
        assert_eq!(m.get(1, 2)?.unwrap().text, "退出后独立写入");
        assert_eq!(m.count(2)?, 1);
        assert!(recover(&s, &c, &m, 8.)?.is_empty());
        Ok(())
    }
}
