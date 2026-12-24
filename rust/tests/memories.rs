use dsbot::store::MemoryStore;
use rusqlite::Result;

#[test]
fn legacy_memory_columns_are_added_only_when_opened_for_writing()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("memory.sqlite3");
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TABLE memories (guild_id INTEGER, no INTEGER, text TEXT, created_at REAL,
            updated_at REAL, via TEXT, PRIMARY KEY (guild_id, no));
         CREATE TABLE dm_memories (user_id INTEGER, no INTEGER, text TEXT, sensitive INTEGER,
            created_at REAL, updated_at REAL, via TEXT, PRIMARY KEY (user_id, no));
         INSERT INTO memories VALUES (3, 1, '原记录', 10, 11, 'chat');
         INSERT INTO dm_memories VALUES (5, 1, '旧版私信', 0, 10, 11, 'chat');",
    )?;
    {
        let view = MemoryStore::open_read_only(&path)?;
        assert_eq!(view.count(3)?, 1);
        assert!(view.clear(3).is_err());
        let pending: usize = view.connection().query_row(
            "SELECT (SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='origin')
                  + (SELECT COUNT(*) FROM pragma_table_info('dm_memories') WHERE name='shared_as')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(pending, 0);
    }
    {
        let upgraded = MemoryStore::open(&path)?;
        let old = upgraded.get(3, 1)?.unwrap();
        assert_eq!((old.text.as_str(), old.origin), ("原记录", None));
        assert!(upgraded.dm_shared(None)?.is_empty());
        assert_eq!(upgraded.dm_get(5, 1)?.unwrap().shared_as, None);
        assert!(upgraded.dm_share(5, 1, Some("甲"))?);
    }
    let view = MemoryStore::open_read_only(&path)?;
    assert_eq!(view.dm_shared(Some(&[5]))?[0].1.text, "旧版私信");
    assert!(view.dm_clear(5, 100.).is_err());
    Ok(())
}

#[test]
fn numbering_is_transactional_and_survives_clear() -> Result<()> {
    let memory = MemoryStore::in_memory()?;
    let db = memory.connection();
    assert_eq!(memory.add(1, "  甲\u{1c} 乙 \r\n丙 ", "chat", 1., None)?, 1);
    assert_eq!(memory.get(1, 1)?.unwrap().text, "甲 乙 丙");
    assert_eq!(memory.clear(1)?, 1);
    assert!(!memory.keeps_numbers(1)?);
    db.execute_batch("CREATE TEMP TRIGGER fail_add BEFORE INSERT ON memories BEGIN SELECT RAISE(ABORT, 'test'); END")?;
    assert!(memory.add(1, "失败", "chat", 2., None).is_err());
    db.execute_batch("DROP TRIGGER fail_add")?;
    assert_eq!(memory.add(1, "成功", "review", 3., None)?, 2);
    assert_eq!(memory.add(2, "另一服", "chat", 4., None)?, 1);
    assert!(!memory.delete(1, 1)?);
    assert!(memory.edit(1, 2, "改写", "command", 5.)?);
    assert_eq!(memory.get(1, 2)?.unwrap().origin, Some(1));
    Ok(())
}

#[test]
fn merge_preserves_gaps_reassigns_foreign_origins_and_never_overwrites_a_copy() -> Result<()> {
    let memory = MemoryStore::in_memory()?;
    for text in ["一", "二", "三", "四"] {
        memory.add(1, text, "chat", 1., None)?;
    }
    memory.delete(1, 2)?;
    memory.delete(1, 4)?;
    assert_eq!(memory.merge_scope(1, -1, None)?, 2);
    assert_eq!(memory.get(-1, 3)?.unwrap().origin, Some(1));
    assert_eq!(memory.count(1)?, 0);
    for (text, origin) in [("一", 1), ("乙", 2), ("乙", 1), ("组外", 7)] {
        memory.add(2, text, "review", 3., Some(origin))?;
    }
    assert_eq!(memory.merge_preview(2, -1)?, (2, 4));
    assert_eq!(memory.merge_scope(2, -1, Some(&[1, 2]))?, 2);
    assert_eq!(memory.merge_scope(2, -1, Some(&[1, 2]))?, 0);
    assert_eq!(memory.get(-1, 5)?.unwrap().text, "乙");
    assert_eq!(memory.get(-1, 6)?.unwrap().origin, Some(2));
    memory.edit(-1, 5, "组内改", "review", 4.)?;
    assert_eq!(memory.get(-1, 5)?.unwrap().origin, Some(2));
    memory.copy_scope(-1, 1)?;
    assert_eq!(memory.add(1, "单独", "chat", 5., None)?, 7);
    memory.edit(1, 5, "组外改", "command", 6.)?;
    assert_eq!(memory.get(1, 5)?.unwrap().origin, Some(1));
    assert_eq!(memory.get(-1, 5)?.unwrap().text, "组内改");
    assert_eq!(memory.get(-1, 5)?.unwrap().origin, Some(2));
    Ok(())
}

#[test]
fn private_memory_changes_revoke_consent_and_keep_clear_time() -> Result<()> {
    let m = MemoryStore::in_memory()?;
    let no = m.dm_add(5, "第一版", false, "chat", 1.)?;
    assert!(m.dm_share(5, no, Some("甲"))?);
    assert!(!m.dm_edit(5, no, Some(" 第一版\n"), None, "review", 2.)?);
    let original = m.dm_get(5, no)?.unwrap();
    assert_eq!(original.updated_at, 1.);
    assert_eq!(original.shared_as.as_deref(), Some("甲"));
    assert!(m.dm_edit(5, no, Some("第二版"), None, "review", 3.)?);
    assert!(m.dm_shared(None)?.is_empty());
    assert!(m.dm_share(5, no, Some("甲"))?);
    assert!(m.dm_edit(5, no, None, Some(true), "review", 4.)?);
    assert!(!m.dm_share(5, no, Some("甲"))?);
    assert!(m.dm_shared(None)?.is_empty());
    assert!(m.dm_edit(5, no, None, Some(false), "review", 5.)?);
    assert!(m.dm_shared(None)?.is_empty());
    assert_eq!(m.dm_cleared_at(5)?, None);
    assert_eq!(m.dm_clear(5, 10.)?, 1);
    assert_eq!(m.dm_clear(5, 11.)?, 0);
    assert_eq!(m.dm_cleared_at(5)?, Some(11.));
    assert!(m.dm_entries(5)?.is_empty());
    assert_eq!(m.dm_add(5, "新的", false, "review", 12.)?, no + 1);
    assert!(m.dm_delete(5, no + 1)?);
    Ok(())
}

#[test]
fn shared_private_memories_are_filtered_batched_and_sorted() -> Result<()> {
    let memory = MemoryStore::in_memory()?;
    for (user, time) in [(901, 4.), (2, 3.), (1, 3.), (2, 5.), (1500, 6.)] {
        let no = memory.dm_add(user, "同文", false, "chat", time)?;
        memory.dm_share(user, no, Some("共享者"))?;
    }
    let mut ids: Vec<_> = (1..=1001).collect();
    ids.extend([901, 2, 1]);
    let shared = memory.dm_shared(Some(&ids))?;
    assert_eq!(
        shared.iter().map(|(u, m)| (*u, m.no)).collect::<Vec<_>>(),
        [(2, 2), (901, 1), (1, 1), (2, 1)]
    );
    assert!(memory.dm_shared(Some(&[]))?.is_empty());
    assert_eq!(memory.dm_shared(None)?.len(), 5);
    Ok(())
}
