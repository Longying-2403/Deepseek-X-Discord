use dsbot::store::{
    Store,
    chat::{Assignment, Conversation, MSGMAP_KEEP},
    sync::{Channel, SyncError},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

type Test = Result<(), Box<dyn std::error::Error>>;
const A: Channel<'static> = (10, 1, "甲");
const B: Channel<'static> = (20, 2, "乙");
const C: Channel<'static> = (30, 1, "丙");

fn say(
    store: &Store,
    conv: &mut Conversation,
    origin: Option<i64>,
    mid: i64,
    text: &str,
) -> rusqlite::Result<()> {
    let sid = conv.next_short_id;
    conv.next_short_id += 1;
    store.append_round(
        conv,
        json!(text),
        "{}",
        &[Assignment::new(sid, mid).with_author(9, "九")],
        1.0,
        origin,
    )
}

#[test]
fn raw_assistant_multimodal_and_history_indexes_survive_restart() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("chat.sqlite3");
    let store = Store::open(&path)?;
    let mut conv = store.load_conversation(10, 1)?;
    assert_eq!(conv.next_short_id, 1);
    let image = json!([{"type":"text","text":"第一行\n🐟"},{"type":"image_url","image_url":{"url":"data:demo"}}]);
    let assistant = " { \"actions\": [] } \n";
    conv.next_short_id = 6;
    store.append_round(
        &mut conv,
        image.clone(),
        assistant,
        &[
            Assignment::new(1, 100).with_author(9, "旧名"),
            Assignment::new(2, 101).with_author(4, "四"),
            Assignment::new(3, 102),
            Assignment::new(4, 103).with_author(9, "新名"),
            Assignment::new(5, 100),
        ],
        34.5,
        None,
    )?;
    let first = conv.turns[0].id;
    store.set_reviewed(&mut conv, first)?;
    store.set_reviewed(&mut conv, 0)?;
    store.save_unvetted(10, &[first + 1, first, first], &[101, 101])?;
    drop(store);
    let store = Store::open_read_only(&path)?;
    let copy = store.load_conversation(10, 1)?;
    assert!(copy == conv);
    assert_eq!(copy.turns[0].content, image);
    assert_eq!(copy.turns[1].content, assistant);
    assert_eq!(copy.reviewed_upto, first);
    assert_eq!(
        store.recent_authors(10, 10, None)?,
        vec![(9, "新名".into()), (4, "四".into())]
    );
    assert_eq!(
        store.load_authors(10, &[1, 3, 2, 1])?,
        BTreeMap::from([(1, (9, "旧名".into())), (2, (4, "四".into()))])
    );
    assert_eq!(
        store.message_rows(10, &[100, 100])?[&100],
        vec![(1, Some("旧名".into())), (5, None)]
    );
    assert!(store.load_msg_origins(10)?.is_empty());
    assert_eq!(store.turn_ids(10)?, BTreeSet::from([first, first + 1]));
    assert_eq!(
        store.load_unvetted(10)?,
        (vec![first, first + 1], BTreeSet::from([101]))
    );
    assert!(store.reset_conversation(10).is_err());
    Ok(())
}

#[test]
fn compact_reset_and_private_memory_index_follow_turn_deletions() -> Test {
    let store = Store::in_memory()?;
    let mut conv = store.load_conversation(10, 1)?;
    say(&store, &mut conv, None, 100, "旧")?;
    say(&store, &mut conv, None, 101, "新")?;
    let (first, second) = (conv.turns[0].id, conv.turns[2].id);
    store.note_dm_memory(first, 10, 9, "旧名")?;
    store.note_dm_memory(first, 10, 9, "新名")?;
    store.note_dm_memory(second, 10, 8, "八")?;
    store.note_dm_memory(second, 10, 7, "七")?;
    assert_eq!(
        store.dm_memory_turns(Some(9), Some(1))?,
        vec![(first, 10, 9, "新名".to_owned())]
    );
    assert!(store.dm_memory_turns(None, Some(2))?.is_empty());
    store.forget_dm_memory(&[(second, 8)])?;
    assert!(store.dm_memory_turns(Some(8), None)?.is_empty());
    assert_eq!(store.dm_memory_turns(Some(7), None)?.len(), 1);
    assert!(store.compact(&mut conv, "超出记录", 5).is_err());
    store.compact(&mut conv, "摘要", 2)?;
    assert!(store.load_conversation(10, 1)? == conv);
    assert_eq!(store.turn_content(first)?, None);
    assert_eq!(
        store.dm_memory_turns(None, None)?,
        vec![(second, 10, 7, "七".to_owned())]
    );
    store.update_turn(second, &json!("编辑"))?;
    assert_eq!(store.turn_content(second)?, Some(json!("编辑")));
    store.mark_dm_noticed(7, "dm_memory", 1.)?;
    store.mark_dm_noticed(7, "dm_memory", 2.)?;
    assert!(store.dm_noticed(7, "dm_memory")?);
    assert!(!store.dm_noticed(8, "dm_memory")?);
    store.save_unvetted(10, &[second], &[])?;
    store.reset_conversation(10)?;
    store.move_conversation(10, 2)?;
    assert_eq!(store.record_guild(10)?, Some(2));
    assert!(store.record_turns(10)?.is_empty());
    assert!(store.load_conversation(10, 2)?.summary.is_none());
    assert!(store.dm_memory_turns(None, None)?.is_empty());
    assert!(store.conversation_channels(1)?.is_empty());
    assert!(store.conversation_channels(2)?.is_empty());
    assert_eq!(store.load_unvetted(10)?, Default::default());
    assert_eq!(store.next_short_id(10)?, 3);
    Ok(())
}

#[test]
fn failed_append_batch_edit_and_compaction_roll_back() -> Test {
    let store = Store::in_memory()?;
    let mut conv = store.load_conversation(10, 1)?;
    say(&store, &mut conv, None, 1, "原文")?;
    let old = conv.clone();
    let id = conv.turns[0].id;
    store.note_dm_memory(id, 10, 9, "九")?;
    store.connection().execute_batch(
        "CREATE TRIGGER fail_write BEFORE UPDATE ON conversations BEGIN SELECT RAISE(ABORT,'test'); END;
         CREATE TRIGGER fail_edit BEFORE UPDATE ON turns WHEN OLD.role='assistant' BEGIN SELECT RAISE(ABORT,'test'); END;"
    )?;
    assert!(
        store
            .append_round(
                &mut conv,
                json!("不会保留"),
                "{}",
                &[Assignment::new(2, 2)],
                2.,
                None
            )
            .is_err()
    );
    assert!(
        store
            .update_turns(&[(id, json!("改写")), (id + 1, json!("改写"))])
            .is_err()
    );
    assert!(store.compact(&mut conv, "不会保留", 2).is_err());
    assert!(old == conv);
    assert!(old == store.load_conversation(10, 1)?);
    assert_eq!(store.load_msgmap(10)?, BTreeMap::from([(1, 1)]));
    assert_eq!(store.dm_memory_turns(None, None)?.len(), 1);
    Ok(())
}

#[test]
fn batches_deduplicate_and_sparse_indexes_survive_a_large_jump() -> Test {
    let store = Store::in_memory()?;
    let mut own = store.load_conversation(10, 1)?;
    say(&store, &mut own, None, 9, "原来的消息")?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    let mut group = store.load_conversation(sync, 0)?;
    let assigned: Vec<_> = (2..=MSGMAP_KEEP + 2)
        .map(|i| Assignment::new(i, i + 100).with_author(i, "某人"))
        .collect();
    group.next_short_id = MSGMAP_KEEP + 3;
    store.append_round(&mut group, json!("许多条"), "{}", &assigned, 2., Some(20))?;
    let ids: Vec<_> = (1..=MSGMAP_KEEP + 120).chain([103, 102, 103]).collect();
    assert_eq!(store.message_rows(sync, &ids)?.len(), MSGMAP_KEEP as usize);
    assert_eq!(store.load_authors(sync, &ids)?.len(), MSGMAP_KEEP as usize);
    assert_eq!(store.msg_origins(sync, &ids)?.len(), MSGMAP_KEEP as usize);
    assert!(store.message_keys(&[102])?.is_empty());
    assert_eq!(store.message_keys(&ids)?, BTreeSet::from([sync, 10]));
    store.mark_reviewed(&ids)?;
    assert_eq!(store.reviewed_turns(sync, 0)?.len(), 2);
    store.unlink_channel(10, 3.)?;
    let mut own = store.load_conversation(10, 1)?;
    assert!(own.sparse);
    say(&store, &mut own, None, 10, "拿回后")?;
    assert_eq!(
        store.load_msgmap(10)?,
        BTreeMap::from([(1, 9), (MSGMAP_KEEP + 3, 10)])
    );
    let mut dense = store.load_conversation(30, 1)?;
    say(&store, &mut dense, None, 9, "另一条")?;
    dense.next_short_id = MSGMAP_KEEP + 4;
    say(&store, &mut dense, None, 10, "跳号")?;
    assert_eq!(
        store.load_msgmap(30)?,
        BTreeMap::from([(MSGMAP_KEEP + 4, 10)])
    );
    Ok(())
}

#[test]
fn membership_order_errors_and_sequence_survive_restart_and_partial_restore() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("chat.sqlite3");
    let store = Store::open(&path)?;
    assert!(matches!(
        store.link_channels(A, A, 2.),
        Err(SyncError::SameChannel)
    ));
    assert_eq!(store.link_channels(A, B, 2.)?, (-1, vec![20, 10]));
    assert_eq!(store.link_channels(A, C, 1.)?, (-1, vec![30]));
    assert!(matches!(
        store.link_channels(C, B, 2.),
        Err(SyncError::AlreadyLinked)
    ));
    store
        .connection()
        .execute("DELETE FROM chat_sync_seq", [])?;
    drop(store);
    let store = Store::open(&path)?;
    let d = (40, 2, "丁");
    assert_eq!(
        store.link_channels(d, (50, 3, "戊"), 1.)?,
        (-2, vec![50, 40])
    );
    assert!(matches!(
        store.link_channels(C, d, 2.),
        Err(SyncError::DifferentGroups)
    ));
    assert_eq!(
        store.syncs()?,
        vec![(-1, vec![20, 10, 30]), (-2, vec![50, 40])]
    );
    assert_eq!(store.sync_place(30)?, Some((1, "丙".to_string())));
    assert_eq!(store.conversation_key(10)?, -1);
    assert_eq!(store.record_guild(-1)?, None);
    assert_eq!(store.unlink_channel(30, 3.)?, (-1, vec![30], vec![20, 10]));
    assert_eq!(store.unlink_channel(10, 3.)?, (-1, vec![10, 20], vec![]));
    assert!(matches!(
        store.unlink_channel(30, 4.),
        Err(SyncError::NotLinked)
    ));
    assert_eq!(store.conversation_key(10)?, 10);
    assert_eq!(store.link_channels(A, B, 4.)?.0, -3);
    Ok(())
}

#[test]
fn leave_rejoin_copies_each_round_once_and_only_from_its_origin() -> Test {
    let store = Store::in_memory()?;
    let mut own = store.load_conversation(30, 1)?;
    say(&store, &mut own, None, 100, "加入前")?;
    say(&store, &mut own, None, 101, "加入前二")?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(20), 200, "别处")?;
    store.link_channels(C, A, 2.)?;
    let mut group = store.load_conversation(sync, 0)?;
    assert_eq!(group.next_short_id, 3);
    say(&store, &mut group, Some(30), 300, "第一次")?;
    assert_eq!(store.conversation_channels(2)?, vec![20]);
    assert_eq!(
        store.load_msg_origins(sync)?,
        BTreeMap::from([(1, 20), (3, 30)])
    );
    assert!(store.recent_authors(sync, 1, Some(10))?.is_empty());
    assert_eq!(
        store.recent_authors(sync, 1, Some(30))?,
        vec![(9, "九".into())]
    );
    store.unlink_channel(30, 3.)?;
    assert_eq!(store.message_keys(&[300])?, BTreeSet::from([sync, 30]));
    let mut own = store.load_conversation(30, 1)?;
    say(&store, &mut own, None, 301, "断开后")?;
    store.link_channels(C, B, 4.)?;
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(30), 302, "第二次")?;
    store.unlink_channel(30, 5.)?;
    let own = store.load_conversation(30, 1)?;
    assert_eq!(
        own.turns
            .iter()
            .step_by(2)
            .map(|t| t.content.as_str().unwrap())
            .collect::<Vec<_>>(),
        ["加入前", "加入前二", "第一次", "断开后", "第二次"]
    );
    assert!(own.turns.iter().all(|t| t.origin.is_none()));
    assert_eq!(
        store.load_msgmap(30)?.into_values().collect::<Vec<_>>(),
        vec![100, 101, 300, 301, 302]
    );
    store.drop_origin(sync, 30, false)?;
    assert_eq!(store.load_msgmap(sync)?, BTreeMap::from([(1, 200)]));
    assert_eq!(store.record_turns(sync)?.len(), 2);
    assert_eq!(store.message_keys(&[300])?, BTreeSet::from([30]));
    Ok(())
}

#[test]
fn summary_origin_tracks_departed_channels_and_preserves_unrelated_text() -> Test {
    let store = Store::in_memory()?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    store.link_channels(C, A, 2.)?;
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(30), 300, "丙的消息")?;
    say(&store, &mut group, Some(20), 200, "乙的消息")?;
    store.compact(&mut group, "丙的摘要", 2)?;
    store.unlink_channel(30, 3.)?;
    assert!(store.load_conversation(30, 1)?.summary.is_none());
    assert_eq!(store.origin_syncs(30)?, vec![sync]);
    store.drop_origin(sync, 40, false)?;
    assert_eq!(
        store.load_conversation(sync, 0)?.summary.as_deref(),
        Some("丙的摘要")
    );
    store.drop_origin(sync, 30, false)?;
    assert!(store.load_conversation(sync, 0)?.summary.is_none());
    assert!(store.origin_syncs(30)?.is_empty());
    assert_eq!(store.record_turns(sync)?[0].content, "乙的消息");
    Ok(())
}

#[test]
fn review_progress_stops_at_unreviewed_gaps() -> Test {
    let store = Store::in_memory()?;
    let mut own = store.load_conversation(10, 1)?;
    say(&store, &mut own, None, 100, "积压")?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(10), 101, "已整理甲")?;
    say(&store, &mut group, Some(20), 201, "已整理乙")?;
    say(&store, &mut group, Some(20), 202, "未整理")?;
    say(&store, &mut group, Some(20), 203, "单独整理")?;
    let through = group.turns[3].id;
    store.set_reviewed(&mut group, through)?;
    store.mark_reviewed(&[group.turns[6].id, group.turns[7].id])?;
    store.unlink_channel(10, 2.)?;
    let a = store.load_conversation(10, 1)?;
    let b = store.load_conversation(20, 2)?;
    assert_eq!(a.reviewed_upto, 0);
    assert_eq!(b.reviewed_upto, b.turns[1].id);
    assert_eq!(
        store.reviewed_turns(10, 0)?,
        BTreeSet::from([a.turns[2].id, a.turns[3].id])
    );
    assert_eq!(
        store.reviewed_turns(20, b.reviewed_upto)?,
        BTreeSet::from([b.turns[4].id, b.turns[5].id])
    );
    Ok(())
}

#[test]
fn stale_records_keep_their_own_numbers_and_buffered_writes_advance_marks() -> Test {
    let store = Store::in_memory()?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    store.link_channels(C, A, 2.)?;
    let mut own = store.load_conversation(10, 1)?;
    say(&store, &mut own, None, 100, "稍后补记")?;
    store.raise_join_marks(10, own.next_short_id)?;
    assert_eq!(store.next_short_id(sync)?, 2);
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(10), 101, "正常拿回")?;
    say(&store, &mut group, Some(30), 301, "组中的消息")?;
    let mut stale = store.load_conversation(30, 1)?;
    say(&store, &mut stale, None, 302, "旧版本写入")?;
    assert_eq!(store.stale_syncs()?, vec![30]);
    store.unlink_channel(30, 3.)?;
    assert!(store.load_conversation(30, 1)? == stale);
    assert_eq!(store.sync_joined_turns(sync)?[&30], 0);
    store.link_channels(C, A, 4.)?;
    // 部分恢复的备份中若还留有上次断开的标记，也要优先按新的加入边界处理。
    store.connection().execute(
        "INSERT INTO chat_sync_kept (sync_id, channel_id, from_turn) VALUES (?,30,0)",
        [sync],
    )?;
    assert!(store.sync_joined_turns(sync)?[&30] > 0);
    store.unlink_channel(10, 5.)?;
    assert_eq!(store.load_msgmap(10)?, BTreeMap::from([(1, 100), (2, 101)]));
    Ok(())
}

#[test]
fn pending_privacy_checks_only_increase_and_survive_reopen() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("chat.sqlite3");
    let store = Store::open(&path)?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    store.mark_scrub(sync, false, true)?;
    store.mark_scrub(sync, true, false)?;
    store.mark_scrub(sync, false, false)?;
    store.save_unvetted(sync, &[2, 1], &[300])?;
    drop(store);
    let store = Store::open(&path)?;
    assert_eq!(store.pending_scrub(sync)?, Some((true, true)));
    assert_eq!(
        store.pending_scrubs()?,
        BTreeMap::from([(sync, (true, true))])
    );
    assert_eq!(
        store.load_unvetted(sync)?,
        (vec![1, 2], BTreeSet::from([300]))
    );
    store.clear_scrub(sync)?;
    assert_eq!(store.pending_scrub(sync)?, None);
    store.mark_scrub(sync, true, false)?;
    store.unlink_channel(10, 2.)?;
    assert!(store.pending_scrubs()?.is_empty());
    assert_eq!(store.load_unvetted(sync)?, Default::default());
    Ok(())
}

#[test]
fn membership_and_record_copies_roll_back_together() -> Test {
    let store = Store::in_memory()?;
    store.connection().execute_batch(
        "CREATE TRIGGER reject_join BEFORE INSERT ON chat_syncs WHEN NEW.channel_id=10
         BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(matches!(
        store.link_channels(A, B, 1.),
        Err(SyncError::Database(_))
    ));
    assert!(store.syncs()?.is_empty());
    store.connection().execute("DROP TRIGGER reject_join", [])?;
    let (sync, _) = store.link_channels(A, B, 1.)?;
    assert_eq!(sync, -1);
    let mut group = store.load_conversation(sync, 0)?;
    say(&store, &mut group, Some(10), 100, "消息")?;
    store.connection().execute_batch(
        "CREATE TRIGGER reject_leave BEFORE DELETE ON chat_syncs WHEN OLD.channel_id=20
         BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(matches!(
        store.unlink_channel(10, 2.),
        Err(SyncError::Database(_))
    ));
    assert_eq!(store.sync_members(sync)?, vec![20, 10]);
    assert_eq!(store.message_keys(&[100])?, BTreeSet::from([sync]));
    assert!(store.load_conversation(sync, 0)? == group);
    assert!(store.record_turns(10)?.is_empty());
    assert_eq!(store.next_short_id(10)?, 1);
    Ok(())
}
