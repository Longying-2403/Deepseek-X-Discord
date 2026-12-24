use dsbot::store::{
    CardStore,
    cards::{CARD_VERSIONS_KEEP, SHARED, ShareChange, clean_card},
};
use rusqlite::Result;
use std::collections::BTreeSet;

#[test]
fn optimistic_updates_history_and_deletion_cutoffs() -> Result<()> {
    let db = CardStore::in_memory()?;
    assert_eq!(clean_card("\x1c\r\n  甲\r\r\n\n乙 \n"), "甲\n\n乙");
    assert!(db.put_if_unchanged(1, 2, "甲", " A ", "chat", 1., None)?);
    assert!(!db.put_if_unchanged(1, 2, "甲", "B", "review", 2., None)?);
    assert!(db.put_if_unchanged(1, 2, "", "B", "command", 3., Some(1.))?);
    assert!(!db.put_if_unchanged(1, 2, "", "C", "review", 4., Some(1.))?);
    assert_eq!(db.get(1, 2)?.unwrap().name, "甲");
    assert!(!db.put(1, 2, "乙", "B", "review", 5.)?);
    let current = db.get(1, 2)?.unwrap();
    assert_eq!((current.name.as_str(), current.updated_at), ("乙", 3.));
    assert!(db.put(1, 2, "", " ", "chat", 6.)?);
    assert!(db.get(1, 2)?.is_none());
    assert_eq!(db.deleted_at(1, 2)?, Some(6.));
    assert_eq!(db.forgotten_at(SHARED, 2)?, Some(6.));
    assert_eq!(db.deleted_at(SHARED, 2)?, None);
    assert_eq!(db.restore_previous(1, 2, "丙", 7.)?.as_deref(), Some("B"));
    assert_eq!(db.restore_previous(1, 2, "", 8.)?.as_deref(), Some("A"));
    assert_eq!(db.get(1, 2)?.unwrap().name, "丙");
    for n in 9..18 {
        db.put(1, 2, "", &n.to_string(), "chat", f64::from(n))?;
    }
    assert_eq!(db.own_texts(1, 2)?.len(), 1 + CARD_VERSIONS_KEEP);
    db.note_seen(1, 2, 1, "丙")?;
    db.put(2, 2, "乙", "别服", "command", 18.)?;
    assert_eq!(db.delete_user(2, 19.)?, (2, CARD_VERSIONS_KEEP));
    assert!(db.seen_in(1)?.is_empty());
    assert_eq!(db.deleted_at(3, 2)?, Some(19.));
    assert_eq!(db.restore_previous(1, 2, "丙", 20.)?, None);
    Ok(())
}

#[test]
fn group_conflicts_keep_history_and_tombstones() -> Result<()> {
    let db = CardStore::in_memory()?;
    db.put(1, 11, "甲", "组里", "chat", 1.)?;
    db.put(2, 11, "别名", "别服", "chat", 2.)?;
    db.put(2, 22, "乙", "已删", "chat", 2.)?;
    db.delete(1, 22, 3.)?;
    db.put(2, 33, "丙", "新卡", "chat", 3.)?;
    assert_eq!(db.merge_scope(1, -1, 4.)?, (1, 0));
    assert_eq!(db.overlap_parts(2, -1)?, (1, 1));
    assert_eq!(db.merge_scope(2, -1, 5.)?, (1, 2));
    assert_eq!(db.merge_scope(2, -1, 6.)?, (0, 0));
    assert_eq!(db.group_scopes()?[&-1], 3);
    assert_eq!(db.get(-1, 11)?.unwrap().text, "组里");
    assert!(db.swaps_on_restore(-1, 11)?);
    assert_eq!(
        db.restore_previous(-1, 11, "", 7.)?.as_deref(),
        Some("别服")
    );
    assert!(!db.swaps_on_restore(-1, 11)?);
    assert_eq!(
        db.restore_previous(-1, 11, "", 8.)?.as_deref(),
        Some("组里")
    );
    assert!(db.get(-1, 22)?.is_none());
    assert_eq!(db.own_texts(-1, 22)?, ["已删"]);
    assert_eq!(db.copy_scope(-1, 2, Some(&BTreeSet::from([33])))?, 1);
    assert_eq!(db.users(2)?, BTreeSet::from([33]));
    assert_eq!(db.deleted_at(2, 22)?, Some(3.));
    assert_eq!(db.copy_scope(-1, 2, Some(&BTreeSet::new()))?, 0);
    assert_eq!(db.count(2)?, 0);
    assert_eq!(db.deleted_at(2, 22)?, Some(3.));
    Ok(())
}

#[test]
fn sharing_is_reversible_and_skips_retired_groups() -> Result<()> {
    let db = CardStore::in_memory()?;
    db.put(11, 1, "甲", "旧卡", "chat", 1.)?;
    db.put(22, 1, "A", "新卡", "chat", 2.)?;
    db.put(22, 1, "A", "最新", "chat", 3.)?;
    db.put(-99, 1, "孤立", "旧组", "chat", 4.)?;
    db.put(0, 3, "无来源", "待分配", "chat", 5.)?;
    db.merge_scope(11, -1, 6.)?;
    db.note_seen(-1, 1, 12, "")?;
    let alive = BTreeSet::from([-1]);
    let change = db.set_shared(true, Ok, &alive, 7.)?;
    assert_eq!(
        change,
        Some(ShareChange {
            shared: true,
            people: 1,
            merged: 1,
            stayed: 0
        })
    );
    assert_eq!(db.set_shared(true, Ok, &alive, 8.)?, None);
    assert_eq!(db.get(0, 1)?.unwrap().text, "最新");
    assert_eq!(db.get(-99, 1)?.unwrap().text, "旧组");
    assert_eq!(db.lowest_scope()?, -99);
    assert_eq!(db.restore_previous(0, 1, "", 9.)?.as_deref(), Some("旧卡"));
    assert_eq!(db.restore_previous(0, 1, "", 10.)?.as_deref(), Some("最新"));
    db.note_seen(0, 1, 33, "")?;
    let changed = db.set_shared(
        false,
        |g| Ok(if g == 11 || g == 12 { -1 } else { g }),
        &alive,
        11.,
    )?;
    assert_eq!(
        changed,
        Some(ShareChange {
            shared: false,
            people: 1,
            merged: 0,
            stayed: 1
        })
    );
    assert_eq!(db.get(-1, 1)?.unwrap().name, "甲");
    assert_eq!(db.get(22, 1)?.unwrap().name, "A");
    assert_eq!(db.get(33, 1)?.unwrap().name, "");
    assert_eq!(db.seen_in(-1)?[&1], BTreeSet::from([11, 12]));
    assert_eq!(db.users(0)?, BTreeSet::from([3]));
    Ok(())
}

#[test]
fn shared_group_view_moves_only_deletion_marks() -> Result<()> {
    let db = CardStore::in_memory()?;
    db.delete(1, 8, 1.)?;
    db.delete(2, 8, 2.)?;
    db.put(1, 8, "甲", "保留", "chat", 3.)?;
    db.set_shared(true, Ok, &BTreeSet::new(), 4.)?;
    let groups = db.for_groups()?;
    assert_eq!(groups.merge_scope(1, -1, 5.)?, (0, 0));
    groups.merge_scope(2, -1, 5.)?;
    assert_eq!(db.deleted_at(-1, 8)?, Some(2.));
    assert_eq!(db.deleted_at(2, 8)?, None);
    groups.copy_scope(-1, 1, None)?;
    groups.drop_scope(-1)?;
    assert_eq!(db.deleted_at(1, 8)?, Some(2.));
    assert_eq!(db.deleted_at(-1, 8)?, None);
    assert_eq!(db.get(0, 8)?.unwrap().text, "保留");
    assert_eq!(db.seen_in(0)?[&8], BTreeSet::from([1]));
    Ok(())
}

#[test]
fn aborted_mode_change_rolls_back_all_cards_and_metadata() -> Result<()> {
    let db = CardStore::in_memory()?;
    db.put(22, 1, "甲", "卡 A", "chat", 1.)?;
    db.put(33, 2, "乙", "卡 B", "chat", 2.)?;
    db.connection().execute_batch(
        "CREATE TRIGGER interrupted BEFORE INSERT ON card_meta
         BEGIN SELECT RAISE(ABORT,'模拟切换中断'); END;",
    )?;
    assert!(db.set_shared(true, Ok, &BTreeSet::new(), 3.).is_err());
    assert!(!db.shared()?);
    assert_eq!(db.get(22, 1)?.unwrap().text, "卡 A");
    assert_eq!(db.get(33, 2)?.unwrap().text, "卡 B");
    assert!(db.seen_in(0)?.is_empty());
    assert_eq!(db.count(0)?, 0);
    db.connection().execute_batch("DROP TRIGGER interrupted;")?;
    db.set_shared(true, Ok, &BTreeSet::new(), 4.)?;
    let route = |g| {
        if g == 33 {
            Err(rusqlite::Error::InvalidQuery)
        } else {
            Ok(g)
        }
    };
    assert!(db.set_shared(false, route, &BTreeSet::new(), 5.).is_err());
    assert!(db.shared()?);
    assert_eq!(db.count(0)?, 2);
    assert_eq!(db.count(22)?, 0);
    assert_eq!(db.count(33)?, 0);
    Ok(())
}

#[test]
fn lookup_is_limited_to_known_names_and_resolves_exact_first() -> Result<()> {
    let db = CardStore::in_memory()?;
    for (user, name) in [(1, "其他昵称"), (2, "小明"), (3, "私聊"), (4, "远处")] {
        db.put(0, user, name, "卡", "chat", 1.)?;
    }
    db.note_seen(0, 1, 11, "小明明")?;
    db.note_seen(0, 1, 11, "")?;
    db.note_seen(0, 1, 22, "Straße")?;
    db.note_seen(0, 2, 22, "小明")?;
    db.note_seen(0, 3, 11, "")?;
    db.note_seen(0, 4, 44, "远处")?;
    let nearby = BTreeSet::from([22]);
    assert_eq!(db.named_here(0, 11)?, [(1, "小明明".into())]);
    assert_eq!(
        db.owners_seen(0, 11)?,
        [(1, "小明明".into()), (3, "私聊".into())]
    );
    assert_eq!(db.owners_near(0, 11, &nearby)?, BTreeSet::from([1, 2, 3]));
    assert_eq!(db.find(0, " ＠STRASSE", 3)?[0].user_id, 1);
    let find = |wanted| db.find_here(0, wanted, 11, 3, Some(&nearby));
    assert!(find("远处")?.is_empty());
    assert!(find("其他昵称")?.is_empty());
    assert_eq!(find("Straße")?[0].shown, "小明明");
    assert!(find("Straße")?[0].local);
    assert!(!find("私聊")?[0].local);
    let hits = find("小明")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].card.user_id, 2);
    assert!(!hits[0].local);
    assert_eq!(find("明明")?[0].shown, "小明明");
    Ok(())
}

#[test]
fn repeated_matches_across_batches_respect_user_order_and_visibility() -> Result<()> {
    let db = CardStore::in_memory()?;
    let guilds = (1..=1000).collect();
    for uid in (1..=1000).rev() {
        db.put(SHARED, uid, "别服昵称", "内容", "chat", 1.)?;
        db.note_seen(SHARED, uid, 1001 - uid, "同名")?;
    }
    // 此人在别服只私信过，不能借全局名字在本服检索。
    db.put(SHARED, 1001, "未公开", "内容", "chat", 1.)?;
    db.note_seen(SHARED, 1001, 2, "")?;
    let owners = db.owners_near(SHARED, 1002, &guilds)?;
    assert_eq!(owners.len(), 1000);
    assert!(!owners.contains(&1001));
    assert!(
        db.find_here(SHARED, "未公开", 1002, 3, Some(&guilds))?
            .is_empty()
    );
    let hits = db.find_here(SHARED, "同名", 1002, 3, Some(&guilds))?;
    assert_eq!(
        hits.iter().map(|h| h.card.user_id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(hits.iter().all(|h| !h.local && h.shown == "同名"));
    Ok(())
}

#[test]
fn older_local_versions_keep_priority_over_imported_soft_deletions() -> Result<()> {
    let db = CardStore::in_memory()?;
    db.put(-1, 1, "甲", "本组一", "chat", 1.)?;
    db.put(-1, 1, "甲", "本组二", "chat", 2.)?;
    db.put(11, 1, "甲", "别服一", "chat", 3.)?;
    db.put(11, 1, "甲", "别服二", "chat", 4.)?;
    db.put(11, 1, "甲", "", "chat", 5.)?;
    assert_eq!(db.merge_scope(11, -1, 6.)?, (0, 0));
    assert_eq!(
        db.restore_previous(-1, 1, "", 7.)?.as_deref(),
        Some("本组一")
    );
    assert!(db.swaps_on_restore(-1, 1)?);
    assert_eq!(
        db.restore_previous(-1, 1, "", 8.)?.as_deref(),
        Some("别服二")
    );
    assert_eq!(
        db.restore_previous(-1, 1, "", 9.)?.as_deref(),
        Some("本组一")
    );
    Ok(())
}

#[test]
fn opening_historical_database_upgrades_version_flags_and_preserves_mode() -> Result<()> {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cards.sqlite3");
    {
        let old = rusqlite::Connection::open(&path)?;
        old.execute_batch(
            "CREATE TABLE card_versions (
              id INTEGER PRIMARY KEY AUTOINCREMENT, guild_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
              text TEXT NOT NULL, replaced_at REAL NOT NULL
             );
             INSERT INTO card_versions VALUES (1,5,9,'旧版本',1.0);"
        )?;
    }
    {
        let db = CardStore::open(&path)?;
        assert_eq!(
            db.restore_previous(5, 9, "测试", 2.)?.as_deref(),
            Some("旧版本")
        );
        db.set_shared(true, Ok, &BTreeSet::new(), 3.)?;
    }
    let db = CardStore::open_read_only(&path)?;
    assert!(db.shared()?);
    assert_eq!(db.get(0, 9)?.unwrap().text, "旧版本");
    assert!(db.delete_user(9, 4.).is_err());
    Ok(())
}
