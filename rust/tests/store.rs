use dsbot::{
    config::AppConfig,
    models::{CustomEmoji, Usage},
    render::render_dm_memory,
    settings::{Context, Scope, Settings},
    store::{
        CardStore, MemoryStore, Store,
        preferences::{PersonaChange, Reach},
        reminders::{Reminder, ReminderScope},
        usage::UsageRecord,
    },
};
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

type Test = Result<(), Box<dyn std::error::Error>>;

#[test]
fn readonly_does_not_create_or_recover_and_wal_is_visible() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("临时/主库.sqlite3");
    assert!(Store::open_read_only(&path).is_err());
    assert!(!path.exists());
    let writer = Store::open(&path)?;
    assert_eq!(
        writer
            .connection()
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
        "wal"
    );
    assert_eq!(
        writer
            .connection()
            .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
        1
    );
    writer.record_usage(&UsageRecord {
        day: "day",
        kind: "mention",
        outcome: "pending",
        cost: 0.5,
        ..Default::default()
    })?;
    {
        let read = Store::open_read_only(&path)?;
        assert_eq!(read.day_stats("day", None, None)?.outcomes["pending"], 1);
        assert!(read.set_outcome(1, "reply").is_err());
        assert!(read.connection().execute("DELETE FROM usage", []).is_err());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in std::fs::read_dir(path.parent().unwrap())? {
            assert_eq!(file?.metadata()?.permissions().mode() & 0o777, 0o600);
        }
    }
    drop(writer);
    for _ in 0..2 {
        let reopened = Store::open(&path)?;
        let stats = reopened.day_stats("day", None, None)?;
        assert_eq!(
            (stats.calls, stats.outcomes["error"], stats.cost),
            (1, 1, 0.5)
        );
    }
    Ok(())
}

#[test]
fn old_usage_is_readable_before_and_after_upgrading() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("previous.sqlite3");
    let db = Store::open(&path)?;
    db.connection().execute_batch(
        "ALTER TABLE usage DROP COLUMN estimated;
        INSERT INTO usage(ts,day,guild_id,channel_id,kind,outcome,hit,miss,cost) VALUES
        (1,'d',1,2,'mention','reply',75,25,0.25), (2,'d',1,2,'mention','uncertain',0,100,0.5)",
    )?;
    drop(db);
    for readonly in [true, false] {
        let db = if readonly {
            Store::open_read_only(&path)?
        } else {
            Store::open(&path)?
        };
        let stats = db.day_stats("d", None, None)?;
        assert_eq!(
            (stats.calls, stats.estimates, stats.hit_rate),
            (2, 1, Some(0.75))
        );
        assert_eq!(db.channel_spent("d", 2)?, 0.75);
        assert_eq!(
            db.connection()
                .prepare("SELECT estimated FROM usage")
                .is_ok(),
            !readonly
        );
    }
    Ok(())
}

#[test]
fn failed_recovery_rolls_back_migrations_and_billing() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("db");
    let init = Store::open(&path)?;
    init.connection().execute_batch("ALTER TABLE reminders DROP COLUMN uncertain_at;
        INSERT INTO usage(ts,day,guild_id,channel_id,kind,outcome) VALUES(1,'d',1,2,'mention','pending');
        INSERT INTO reminders(owner_id,owner_name,guild_id,channel_id,dm,private,targets,text,due_at,created_at,status)
            VALUES(1,'甲',1,2,0,0,'[]','测试',10,1,'sending');
        CREATE TRIGGER stop_recovery BEFORE UPDATE ON reminders BEGIN SELECT RAISE(ABORT,'test'); END;")?;
    drop(init);
    assert!(Store::open(&path).is_err());
    let db = Connection::open(&path)?;
    assert_eq!(
        db.query_row("SELECT outcome FROM usage", [], |r| r.get::<_, String>(0))?,
        "pending"
    );
    assert!(db.prepare("SELECT uncertain_at FROM reminders").is_err());
    db.execute_batch("DROP TRIGGER stop_recovery")?;
    drop(db);
    let retry = Store::open_at(&path, 100.)?;
    assert_eq!(retry.reminder(1)?.unwrap().status, "uncertain");
    drop(retry);
    let again = Store::open_at(&path, 300.)?;
    assert!(again.reminders_of(1, Some(101.))?.is_empty());
    assert!(again.reminders_due(301.)?.is_empty());
    Ok(())
}

#[test]
fn settings_personas_and_private_scopes_survive_reopening() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("settings");
    let db = Store::open(&path)?;
    let defaults = AppConfig::default().defaults;
    let mut settings = Settings::with_store(&defaults, &db)?;
    settings.set(Scope::Guild(9), "persona", &json!("服务器"))?;
    settings.set(Scope::Channel(2), "persona", &json!("频道"))?;
    settings.unset(Scope::Channel(2), "persona")?;
    let mut edit = PersonaChange {
        ts: 1.,
        scope: Scope::Guild(9),
        old: None,
        new: Some("服务器".into()),
        by_user: 8,
        via: "command".into(),
    };
    let first = db.add_persona_change(&edit, "")?;
    edit.scope = Scope::Channel(2);
    let second = db.add_persona_change(&edit, "")?;
    edit.via = "undo".into();
    db.add_persona_change(&edit, "")?;
    assert!(db.last_persona_change(&[])?.is_none());
    let scopes = [Scope::Guild(9), Scope::Channel(2)];
    assert_eq!(db.last_persona_change(&scopes)?.unwrap().0, second);
    db.mark_persona_reverted(second)?;
    assert_eq!(db.last_persona_change(&scopes)?.unwrap().0, first);
    db.set_dm_home(7, 9, Some(80))?;
    db.set_dm_home(7, 10, None)?;
    db.set_dm_home(8, 9, None)?;
    db.set_dm_prompt(7, 9, " 偏好 ")?;
    db.set_dm_prompt(7, 10, "另一个")?;
    db.set_dm_prompt(7, 10, "  \n")?;
    db.set_dm_reach(
        7,
        Some(&Reach {
            level: "low".into(),
            from_hour: Some(22),
            until_hour: Some(8),
        }),
    )?;
    db.join_group(10, -1, 1.)?;
    db.join_group(9, -1, 1.)?;
    drop(settings);
    drop(db);
    let db = Store::open(&path)?;
    let settings = Settings::with_store(&defaults, &db)?;
    assert_eq!(
        settings.get(
            "persona",
            Context {
                guild_id: Some(9),
                channel_id: Some(2),
                ..Default::default()
            }
        ),
        Some(&json!("服务器"))
    );
    assert_eq!(db.dm_prompt(7, 9)?, "偏好");
    assert_eq!(db.dm_prompt(7, 10)?, "");
    assert_eq!(db.dm_prompt(8, 9)?, "");
    assert_eq!(db.dm_homes()?[&80], (7, 10));
    assert_eq!(db.dm_users_for_guild(9)?.len(), 2);
    assert_eq!(db.dm_reach_channels()?[&80].1.until_hour, Some(8));
    db.set_dm_reach(7, None)?;
    assert!(db.dm_reach(7)?.is_none());
    assert_eq!(db.group_members(-1)?, [10, 9]);
    assert_eq!(db.dm_people()?.len(), 1);
    Ok(())
}

#[test]
fn stats_count_only_chat_cache_and_settle_at_completion() -> Test {
    let db = Store::in_memory()?;
    let tokens = Usage {
        prompt_tokens: 10,
        hit: 7,
        miss: 3,
        output: 9,
        reasoning: 1,
        estimated: false,
    };
    let record = UsageRecord {
        ts: 5.,
        day: "B",
        guild_id: 3,
        channel_id: 4,
        kind: "mention",
        outcome: "pending",
        tokens,
        cost: 0.125,
    };
    let id = db.record_usage(&UsageRecord { day: "A", ..record })?;
    db.update_usage(id, "reply", tokens, 0.25, Some(7.), Some("B"))?;
    for (kind, outcome) in [
        ("search", "music"),
        ("image", "reply"),
        ("link", "reply"),
        ("summary", "summary"),
        ("proactive", "error"),
    ] {
        db.record_usage(&UsageRecord {
            kind,
            outcome,
            ..record
        })?;
    }
    assert_eq!(db.day_stats("A", None, None)?.calls, 0);
    assert_eq!(db.count_usage("B", 3, "mention")?, 1);
    assert_eq!(db.channel_spent("B", 4)?, 0.875);
    assert_eq!(db.spend_by_guild("B")?[&3], 0.875);
    let stats = db.day_stats("B", Some(3), None)?;
    assert_eq!(
        (stats.calls, stats.hit, stats.miss, stats.output, stats.cost),
        (3, 7, 3, 27, 0.5)
    );
    assert_eq!(stats.hit_rate, Some(0.7));
    assert_eq!(db.day_stats("B", None, Some(5))?.hit_rate, None);
    Ok(())
}

#[test]
fn reminder_delivery_never_claims_twice_or_retries_uncertain() -> Test {
    let db = Store::in_memory()?;
    let r = Reminder {
        id: 0,
        owner_id: 1,
        owner_name: "甲".into(),
        guild_id: 2,
        channel_id: 3,
        dm: false,
        private: false,
        targets: vec![(8, "乙".into())],
        text: "内容".into(),
        say: None,
        due_at: 10.,
        created_at: 2.,
        status: "pending".into(),
    };
    let id = db.add_reminder(&r)?;
    db.add_reminder(&r)?;
    db.add_reminder(&Reminder {
        dm: true,
        owner_id: 4,
        status: "set".into(),
        ..r
    })?;
    assert!(db.move_reminder(id, "pending", "set")?);
    assert!(!db.move_reminder(id, "pending", "cancelled")?);
    assert_eq!(db.guild_reminders(2)?.len(), 1);
    assert_eq!(db.reminders_due(10.)?.len(), 2);
    assert!(db.move_reminder(id, "set", "sending")?);
    assert!(!db.move_reminder(id, "set", "sending")?);
    db.mark_delivery_uncertain(id, 90.)?;
    db.tidy_reminders(4., 80.)?;
    assert_eq!(db.reminders_due(100.)?.len(), 1);
    assert!(db.reminders_of(1, None)?.is_empty());
    assert_eq!(db.reminders_of(1, Some(85.))?.len(), 1);
    assert_eq!(db.drop_reminders(ReminderScope::Owner(1))?, 1);
    assert_eq!(db.drop_reminders(ReminderScope::Guild(2))?, 1);
    Ok(())
}

#[test]
fn automatic_interests_never_replace_manual_blocks_and_notes_keep_order() -> Test {
    let db = Store::in_memory()?;
    db.set_interest(1, "不搜", "blocked", 1.)?;
    db.set_interest(1, "保留", "manual", 1.)?;
    db.note_interests(1, &["不搜", "甲", "乙"], 2., 1)?;
    db.use_interest(1, "丙", 3., 1)?;
    let topics = db.interests(1)?;
    assert_eq!(topics.len(), 3);
    assert_eq!(topics[0].0, "丙");
    assert_eq!(topics[2].1, "blocked");
    assert!(db.delete_interest(1, "丙")?);
    db.set_bubble_state(1, 2., 3, "day", 4)?;
    assert_eq!(db.bubble_state(1)?.1, 3);
    db.add_bubble_links(1, &["one"], 1., 1)?;
    db.add_bubble_links(1, &["two"], 2., 1)?;
    assert_eq!(db.bubble_links(1, 20)?, ["two"]);
    db.clear_interests(1)?;
    assert!(db.interests(1)?.is_empty());
    assert!(db.bubble_links(1, 20)?.is_empty());
    assert_eq!(db.bubble_state(1)?, Default::default());
    db.set_announce_channel(10, Some(2))?;
    db.set_announce_off(3, true)?;
    assert!(db.announce_off(3)?);
    assert_eq!(db.announce_channels()?[&10], 2);
    db.add_announcement(1., "guild", "标题", "示例", (1, 2, 0))?;
    db.set_announce_channel(10, None)?;
    assert!(db.announce_channel(10)?.is_none());
    db.add_channel_note(10, "旧", 1.)?;
    db.add_channel_note(10, "新", 2.)?;
    db.tidy_channel_notes(2.)?;
    let notes = db.channel_notes(10)?;
    assert_eq!(notes[0].1, "新");
    db.drop_channel_notes(&[notes[0].0])?;
    assert!(db.channel_notes(10)?.is_empty());
    Ok(())
}

#[test]
fn failure_before_dm_withdrawal_keeps_exit_and_original_card_mode_for_retry() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("chat");
    let db = Store::open(&path)?;
    let cards = CardStore::in_memory()?;
    let memory = MemoryStore::in_memory()?;
    db.join_group(1, -1, 1.)?;
    db.join_group(2, -1, 2.)?;
    db.set_dm_home(11, 2, Some(999))?;
    let mut conv = db.load_conversation(100, 1)?;
    let attached = render_dm_memory("甲", &["撤回".into()]).join("\n");
    db.append_round(
        &mut conv,
        json!(format!("{attached}\n#1 甲：保留")),
        "{}",
        &[],
        3.,
        None,
    )?;
    db.note_dm_memory(conv.turns[0].id, 100, 11, "甲")?;
    db.start_leaving(2, 4.)?;
    db.connection().execute_batch("CREATE TRIGGER fail_delete BEFORE DELETE ON dm_memory_attached BEGIN SELECT RAISE(ABORT,'test'); END")?;
    let mut cfg = AppConfig::default();
    cfg.bot.shared_cards = true;
    assert!(db.recover_storage(&cards, &memory, &cfg, 5.).is_err());
    assert_eq!(db.leaving()?.len(), 2);
    assert!(!cards.shared()?);
    assert!(
        db.record_turns(100)?[0]
            .content
            .as_str()
            .unwrap()
            .contains("撤回")
    );
    db.connection().execute_batch("DROP TRIGGER fail_delete")?;
    drop(db);
    let db = Store::open(&path)?;
    assert_eq!(db.recover_storage(&cards, &memory, &cfg, 6.)?.withdrawn, 1);
    assert_eq!(db.record_turns(100)?[0].content, "#1 甲：保留");
    assert!(db.leaving()?.is_empty());
    assert!(cards.shared()?);
    Ok(())
}

#[test]
fn an_emoji_is_described_once_and_failures_wait_longer_each_time() -> Test {
    let dir = tempdir()?;
    let path = dir.path().join("主库.sqlite3");
    let db = Store::open(&path)?;
    assert!(db.emoji_note(7)?.is_none());
    let mut now = 1000.;
    for wait in [600., 3600., 21600., 129600.] {
        db.save_emoji_note(7, "", now)?;
        let failed = db.emoji_note(7)?.unwrap();
        assert!(failed.note.is_empty());
        assert!(
            !failed.due(now + wait - 1.) && failed.due(now + wait),
            "{wait}"
        );
        now += wait;
    }
    db.save_emoji_note(7, "流泪的青蛙", now)?;
    // 别的频道同时在看，那边没看成：已经有的说明不能丢。
    db.save_emoji_note(7, "", now + 1.)?;
    drop(db);

    // ID 用满 64 位也存得下、查得到，重开以后还在。
    let db = Store::open(&path)?;
    db.save_emoji_note(u64::MAX, "最后一个", now)?;
    let known = db.emoji_note(7)?.unwrap();
    assert_eq!(known.note, "流泪的青蛙");
    assert!(!known.due(now + 1e9));
    let emoji = |id, note: &str| CustomEmoji {
        id,
        name: "x".into(),
        note: note.into(),
    };
    let mut all = [
        emoji(7, ""),
        emoji(8, ""),
        emoji(u64::MAX, ""),
        emoji(0, "普通"),
    ];
    db.note_emojis(&mut all)?;
    let notes: Vec<_> = all.iter().map(|e| e.note.as_str()).collect();
    assert_eq!(notes, ["流泪的青蛙", "", "最后一个", "普通"]);
    Ok(())
}
