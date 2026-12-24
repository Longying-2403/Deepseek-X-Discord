//! 三库独立提交，故障测试覆盖组变更前后的两个恢复分支。
use dsbot::store::{
    CardStore, MemoryStore, Store,
    groups::{durable, leftovers, link, plan_link, plan_unlink, recover, start_groups, unlink},
};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn world() -> rusqlite::Result<(Store, CardStore, MemoryStore)> {
    Ok((
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
    ))
}

fn level(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "synchronous", |row| row.get(0))
}

#[test]
fn full_sync_restores_each_connection_after_nested_operations_and_failures() -> TestResult {
    let (s, c, m) = world()?;
    let dbs = [s.connection(), c.connection(), m.connection()];
    dbs[1].pragma_update(None, "synchronous", "OFF")?;
    durable(&dbs, || {
        for db in dbs {
            assert_eq!(level(db)?, 2);
        }
        durable(&dbs, || Ok(()))?;
        for db in dbs {
            assert_eq!(level(db)?, 2);
        }
        Ok(())
    })?;
    assert!(
        durable(&dbs, || dbs[0]
            .execute("INSERT INTO non_existent VALUES (1)", []))
        .is_err()
    );
    assert_eq!(dbs.map(|db| level(db).unwrap()), [1, 0, 1]);
    let tx = dbs[1].unchecked_transaction()?;
    assert!(durable(&dbs, || Ok(())).is_err());
    assert_eq!(level(dbs[0])?, 1);
    tx.rollback()?;
    Ok(())
}

#[test]
fn preview_is_read_only_and_leaver_takes_only_their_people() -> TestResult {
    let (s, c, m) = world()?;
    m.add(1, "加入方", "command", 1., None)?;
    m.add(2, "原服务器", "command", 1., None)?;
    c.put(2, 11, "甲", "原卡", "command", 1.)?;
    c.put(1, 11, "甲", "另一张", "command", 2.)?;
    c.put(1, 12, "乙", "仅来过一服", "command", 3.)?;
    c.put(2, 13, "丙", "仅来过二服", "command", 3.)?;
    let preview = plan_link(&s, &c, &m, 1, 2)?;
    assert_eq!(preview.key(), (1, 2, None));
    assert_eq!(
        (
            preview.memories_added,
            preview.memory_total,
            preview.cards_kept
        ),
        (1, 2, 1)
    );
    assert!(preview.renumbered);
    assert!(s.groups()?.is_empty());
    let joined = link(&s, &c, &m, 1, 2, 4.)?;
    let g = joined.group_id;
    assert_eq!(joined.members, [2, 1]);
    assert_eq!(c.get(g, 11)?.unwrap().text, "原卡");
    assert_eq!(m.get(g, 2)?.unwrap().text, "加入方");
    assert!(plan_link(&s, &c, &m, 1, 1).is_err());
    assert!(plan_link(&s, &c, &m, 1, 2).is_err());
    assert_eq!(plan_link(&s, &c, &m, 1, 3)?.key(), (3, 1, Some(g)));
    link(&s, &c, &m, 1, 3, 5.)?;
    let pending = plan_unlink(&s, &c, &m, 1)?;
    assert_eq!(pending.key(), (g, &[2, 3][..]));
    assert_eq!(
        (
            pending.cards_taken,
            pending.cards_moved_out,
            pending.memories
        ),
        (2, 1, 2)
    );
    let left = unlink(&s, &c, &m, 1, 6.)?;
    assert_eq!(left.members, [2, 3]);
    assert_eq!(c.users(1)?, BTreeSet::from([11, 12]));
    assert_eq!(c.users(g)?, BTreeSet::from([11, 13]));
    assert!(m.entries(1)? == m.entries(g)?);
    assert_eq!(s.group_epoch(1), 2);
    assert_eq!(s.group_epoch(2), 1);
    let last = unlink(&s, &c, &m, 3, 7.)?;
    assert_eq!(last.dissolved, Some(2));
    assert!(s.groups()?.is_empty());
    assert_eq!(m.count(g)?, 0);
    assert_eq!(c.users(2)?, BTreeSet::from([11, 13]));
    assert_eq!(m.count(2)?, 2);
    assert_eq!(m.count(3)?, 2);
    Ok(())
}

#[test]
fn restart_after_partial_leave_replaces_stale_copy_before_changing_card_mode() -> TestResult {
    let folder = tempfile::tempdir()?;
    let open = || -> rusqlite::Result<_> {
        Ok((
            Store::open(&folder.path().join("chat.sqlite3"))?,
            CardStore::open(&folder.path().join("cards.sqlite3"))?,
            MemoryStore::open(&folder.path().join("memory.sqlite3"))?,
        ))
    };
    let g = {
        let (s, c, m) = open()?;
        c.put(2, 11, "甲", "已删除", "command", 1.)?;
        m.add(2, "保留", "chat", 1., None)?;
        m.add(2, "撤回", "chat", 1., None)?;
        let g = link(&s, &c, &m, 1, 2, 2.)?.group_id;
        link(&s, &c, &m, 3, 1, 3.)?;
        c.note_seen(g, 11, 3, "甲")?;
        s.start_leaving(3, 4.)?;
        c.copy_scope(g, 3, Some(&BTreeSet::from([11])))?;
        m.copy_scope(g, 3)?;
        c.delete(g, 11, 5.)?;
        m.delete(g, 2)?;
        // 模拟磁盘写入失败，不能提前切换成员归属或人设卡模式。
        m.connection().execute_batch(
            "CREATE TEMP TRIGGER stop_copy BEFORE INSERT ON memories
             WHEN NEW.guild_id = 3 BEGIN SELECT RAISE(ABORT, 'test'); END",
        )?;
        assert!(start_groups(&s, &c, &m, true, 6.).is_err());
        assert!(!c.shared()?);
        assert_eq!(s.group_of(3)?, Some(g));
        assert_eq!(s.leaving()?, [(3, g)]);
        assert_eq!(m.count(3)?, 2);
        for db in [s.connection(), c.connection(), m.connection()] {
            assert_eq!(level(db)?, 1);
        }
        g
    };
    let (s, c, m) = open()?;
    let result = start_groups(&s, &c, &m, true, 7.)?;
    assert_eq!(result.recovered, [(3, g)]);
    assert!(result.change.unwrap().shared);
    assert!(c.shared()?);
    assert!(c.get(0, 11)?.is_none());
    assert_eq!(m.count(3)?, 1);
    assert!(m.get(3, 2)?.is_none());
    assert_eq!(s.memory_scope(3)?, 3);
    assert!(recover(&s, &c, &m, 8.)?.is_empty());
    Ok(())
}

#[test]
fn leave_after_unmap_does_not_overwrite_new_independent_entries() -> TestResult {
    let (s, c, m) = world()?;
    m.add(2, "旧记忆", "chat", 1., None)?;
    let g = link(&s, &c, &m, 1, 2, 1.)?.group_id;
    link(&s, &c, &m, 3, 2, 2.)?;
    s.start_leaving(3, 3.)?;
    m.copy_scope(g, 3)?;
    c.copy_scope(g, 3, Some(&BTreeSet::new()))?;
    s.unmap(3)?;
    m.add(3, "退出后", "command", 4., None)?;
    assert_eq!(recover(&s, &c, &m, 5.)?, [(3, g)]);
    assert_eq!(m.get(3, 2)?.unwrap().text, "退出后");
    assert_eq!(m.count(g)?, 1);
    assert!(s.leaving()?.is_empty());
    Ok(())
}

#[test]
fn recovery_finishes_a_join_and_never_sweeps_a_pending_leaver() -> TestResult {
    let (s, c, m) = world()?;
    let g = link(&s, &c, &m, 1, 2, 1.)?.group_id;
    m.add(3, "即将退出", "chat", 2., Some(99))?;
    s.join_group(3, g, 3.)?;
    recover(&s, &c, &m, 4.)?;
    assert_eq!(m.count(3)?, 0);
    assert_eq!(m.get(g, 1)?.unwrap().origin, Some(3));
    s.start_leaving(3, 5.)?;
    m.copy_scope(g, 3)?;
    m.delete(g, 1)?;
    link(&s, &c, &m, 4, 2, 6.)?;
    assert_eq!(m.count(g)?, 0);
    assert!(plan_link(&s, &c, &m, 3, 5).is_err());
    recover(&s, &c, &m, 7.)?;
    assert_eq!(m.count(3)?, 0);
    Ok(())
}

#[test]
fn isolated_member_keeps_known_origins_and_orphans_are_only_reported() -> TestResult {
    let (s, c, m) = world()?;
    let group = s.new_group_id(0)?;
    s.join_group(1, group, 1.)?;
    m.add(1, "原本来自二服", "chat", 1., Some(2))?;
    m.add(-8, "旧组", "review", 1., None)?;
    c.put(-8, 22, "甲", "遗留", "chat", 1.)?;
    m.add(-9, "仅剩序号", "review", 1., None)?;
    m.clear(-9)?;
    assert_eq!(recover(&s, &c, &m, 2.)?, [(1, group)]);
    assert_eq!(m.get(1, 1)?.unwrap().origin, Some(2));
    let orphaned = BTreeMap::from([(-8, (1, 1))]);
    assert_eq!(leftovers(&s, &c, &m)?, orphaned);
    let new_group = link(&s, &c, &m, 2, 1, 3.)?.group_id;
    assert_eq!(new_group, -10);
    assert_eq!(m.get(new_group, 1)?.unwrap().origin, Some(2));
    assert_eq!(leftovers(&s, &c, &m)?, orphaned);
    Ok(())
}

#[test]
fn shared_card_mode_moves_tombstones_but_not_cards() -> TestResult {
    let (s, c, m) = world()?;
    c.put(1, 11, "甲", "保留", "chat", 1.)?;
    c.put(2, 12, "乙", "已删", "chat", 1.)?;
    c.delete(2, 12, 2.)?;
    start_groups(&s, &c, &m, true, 3.)?;
    let linked = link(&s, &c, &m, 1, 2, 4.)?;
    assert_eq!((linked.cards_moved, linked.cards_kept), (0, 0));
    assert_eq!(c.deleted_at(linked.group_id, 12)?, Some(2.));
    assert!(c.get(0, 11)?.is_some());
    assert!(c.get(linked.group_id, 11)?.is_none());
    unlink(&s, &c, &m, 1, 5.)?;
    assert_eq!(c.deleted_at(1, 12)?, Some(2.));
    assert_eq!(c.deleted_at(2, 12)?, Some(2.));
    start_groups(&s, &c, &m, false, 6.)?;
    assert!(c.get(1, 11)?.is_some());
    assert!(c.get(2, 11)?.is_none());
    Ok(())
}
