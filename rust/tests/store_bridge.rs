//! Python 先造临时数据库，Rust 只读核对后接管并恢复，再交回 Python 逐表检查。
use dsbot::{
    config::AppConfig,
    models::Usage,
    settings::{Context, Scope, Settings},
    store::{
        CardStore, MemoryStore, Store, chat::Assignment, reminders::Reminder, usage::UsageRecord,
    },
};
use serde_json::{Value, json};
use std::path::PathBuf;

#[test]
fn python_sqlite_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let Some(dir) = std::env::var_os("DSBOT_STORE_CASES") else {
        return Ok(());
    };
    let dir = PathBuf::from(dir);
    let data: Value = serde_json::from_slice(&std::fs::read(dir.join("cases.json"))?)?;
    let raw = data["raw"].as_str().unwrap();
    let source = dir.join("input");
    let chat = source.join("chat.sqlite3");
    let card = source.join("cards.sqlite3");
    let mem = source.join("memory.sqlite3");
    let cfg = AppConfig::default();
    let day = "2025-01-03";
    {
        let db = Store::open_read_only(&chat)?;
        let cards = CardStore::open_read_only(&card)?;
        let memory = MemoryStore::open_read_only(&mem)?;
        assert!(db.set_dm_prompt(11, 1, "只读测试").is_err());
        assert!(cards.put(1, 12, "乙", "只读测试", "chat", 11.).is_err());
        assert!(memory.add(1, "只读测试", "chat", 11., None).is_err());
        assert_eq!(db.day_stats(day, None, None)?.outcomes["pending"], 1);
        assert_eq!(db.reminder(1)?.unwrap().status, "sending");
        assert_eq!(db.group_members(-1)?, [1, 2]);
        assert_eq!(db.leaving()?, [(2, -1)]);
        assert_eq!(db.sync_members(-1)?, [201, 202]);
        assert_eq!(db.load_msg_origins(-1)?[&1], 202);
        assert_eq!(db.pending_scrub(-1)?, Some((true, false)));
        let history = db.load_conversation(100, 1)?;
        assert_eq!(history.turns[0].content, data["blocks"]);
        assert_eq!(history.turns[1].content, raw);
        assert_eq!(cards.get(-1, 12)?.unwrap().text, "新版");
        assert_eq!(memory.entries(-1)?.len(), 2);
        assert_eq!(memory.dm_shared(None)?.len(), 1);
        let settings = Settings::with_store(&cfg.defaults, &db)?;
        assert_eq!(
            settings.get(
                "persona",
                Context {
                    guild_id: Some(1),
                    ..Default::default()
                }
            ),
            Some(&json!("初始设定"))
        );
    }
    {
        let db = Store::open_at(&chat, 30.)?;
        let cards = CardStore::open(&card)?;
        let memory = MemoryStore::open(&mem)?;
        let recovered = db.recover_storage(&cards, &memory, &cfg, 30.)?;
        assert_eq!(recovered.groups.recovered, [(2, -1), (1, -1)]);
        assert_eq!(recovered.withdrawn, 1);
        assert_eq!(recovered.scrubbed, 2);
        assert!(db.pending_scrubs()?.is_empty());
        let sync = db.record_turns(-1)?;
        assert_eq!(sync[0].content, "#1 甲：跨服可见");
        assert_eq!(sync[0].origin, Some(202));
        assert!(!sync[1].content.as_str().unwrap().contains("who"));
        assert!(db.groups()?.is_empty());
        assert!(db.leaving()?.is_empty());
        assert_eq!(db.dm_memory_turns(None, None)?.len(), 1);
        let mut settings = Settings::with_store(&cfg.defaults, &db)?;
        settings.set(Scope::Guild(1), "persona", &json!("新设定"))?;
        db.set_dm_prompt(11, 1, " 修改 A ")?;
        assert_eq!(db.dm_prompt(11, 2)?, "B 偏好");
        let mut conv = db.load_conversation(100, 1)?;
        let text = conv.turns[2].content.as_str().unwrap();
        assert!(text.contains("仍可见") && !text.contains("仅原组可见"));
        conv.next_short_id = 4;
        db.append_round(
            &mut conv,
            json!("#3 甲：追加"),
            raw,
            &[Assignment::new(3, 1003).with_author(11, "甲")],
            32.,
            None,
        )?;
        db.record_usage(&UsageRecord {
            ts: 32.,
            day,
            guild_id: 1,
            channel_id: 100,
            kind: "mention",
            outcome: "reply",
            tokens: Usage {
                prompt_tokens: 16,
                hit: 12,
                miss: 4,
                output: 8,
                reasoning: 2,
                estimated: false,
            },
            cost: 0.25,
        })?;
        let stats = db.day_stats(day, Some(1), Some(100))?;
        assert_eq!(
            (stats.calls, stats.output, stats.outcomes["error"]),
            (2, 18, 1)
        );
        assert_eq!((stats.hit_rate, stats.cost), (Some(0.75), 0.375));
        assert_eq!(db.reminders_due(30.)?.len(), 1);
        assert_eq!(db.reminders_of(11, Some(25.))?.len(), 2);
        assert!(!db.move_reminder(1, "sending", "done")?);
        assert!(db.move_reminder(2, "set", "done")?);
        db.add_reminder(&Reminder {
            due_at: 50.,
            created_at: 31.,
            status: "set".into(),
            ..db.reminder(2)?.unwrap()
        })?;
        cards.put(1, 12, "乙", "第三版", "command", 32.)?;
        memory.add(2, "续写", "chat", 32., Some(2))?;
        memory.dm_share(11, 2, None)?;
        let mut cfg = cfg;
        cfg.bot.shared_cards = true;
        let again = db.recover_storage(&cards, &memory, &cfg, 35.)?;
        assert!(again.groups.recovered.is_empty());
        assert!(cards.shared()?);
        assert_eq!((again.withdrawn, again.scrubbed), (0, 0));
    }
    let old = dir.join("legacy");
    {
        let path = old.join("chat.sqlite3");
        let readonly = Store::open_read_only(&path)?;
        assert_eq!(
            readonly.connection().query_row(
                "SELECT COUNT(*) FROM pragma_table_info('turns') WHERE name='origin'",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            0
        );
        drop(readonly);
        let db = Store::open(&path)?;
        let mut conv = db.load_conversation(5, 1)?;
        assert_eq!(conv.reviewed_upto, 7);
        assert_eq!(db.load_conversation(6, 1)?.reviewed_upto, 0);
        assert_eq!(conv.turns[0].content, "旧原文");
        assert_eq!(db.dm_memory_turns(None, None)?.len(), 1);
        conv.next_short_id = 10;
        db.append_round(
            &mut conv,
            json!("升级后"),
            raw,
            &[Assignment::new(9, 999).with_author(11, "甲")],
            40.,
            None,
        )?;
        let cards = CardStore::open(&old.join("cards.sqlite3"))?;
        assert_eq!(
            cards
                .connection()
                .query_row("SELECT merged FROM card_versions", [], |r| r
                    .get::<_, i64>(0))?,
            0
        );
        let memory = MemoryStore::open(&old.join("memory.sqlite3"))?;
        assert_eq!(memory.get(1, 1)?.unwrap().origin, None);
        assert_eq!(memory.dm_get(11, 1)?.unwrap().shared_as, None);
    }
    let fresh = dir.join("fresh");
    Store::open(&fresh.join("chat.sqlite3"))?.set_dm_prompt(99, 1, "新库")?;
    CardStore::open(&fresh.join("cards.sqlite3"))?.put(1, 99, "甲", "新卡", "chat", 20.)?;
    MemoryStore::open(&fresh.join("memory.sqlite3"))?.add(1, "新记忆", "chat", 20., None)?;
    Ok(())
}
