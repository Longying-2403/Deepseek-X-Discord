//! 接手 Python 版留下的数据库。`reference/databases` 里是 Python 版建的三个库：
//! `before` 停在一次没做完的退组和一条没发完的提醒，`after` 是 Python 版自己恢复、又写了几笔以后的样子，
//! `legacy` 是更早的旧格式。Rust 版接手以后，每张表都要和 `after` 一样。
use dsbot::{
    config::AppConfig,
    models::Usage,
    settings::{Context, Scope, Settings},
    store::{
        CardStore, MemoryStore, Store, chat::Assignment, reminders::Reminder, usage::UsageRecord,
    },
};
use rusqlite::{Connection, types::ValueRef};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const RAW: &str = " { \"actions\": [{\"type\":\"reply\",\"messages\":[\"保留原文🐟\"]}] } \n";

fn script(set: &str, name: &str) -> Test<String> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/databases");
    Ok(std::fs::read_to_string(
        folder.join(set).join(format!("{name}.sql")),
    )?)
}

/// 照着 SQL 建出三个库的文件，依次是聊天、人设卡、记忆。
fn restore(folder: &Path, set: &str, journal: &str) -> Test<[PathBuf; 3]> {
    let mut paths = [(); 3].map(|_| PathBuf::new());
    for (path, name) in paths.iter_mut().zip(["chat", "cards", "memory"]) {
        *path = folder.join(format!("{set}-{name}.sqlite3"));
        let db = Connection::open(&path)?;
        db.pragma_update(None, "journal_mode", journal)?;
        db.execute_batch(&script(set, name)?)?;
    }
    Ok(paths)
}

/// 每张表的全部内容，不管行的先后。
fn tables(db: &Connection) -> Test<BTreeMap<String, Vec<String>>> {
    let names: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = BTreeMap::new();
    for table in names {
        let mut query = db.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let columns: Vec<_> = query.column_names().iter().map(|c| c.to_string()).collect();
        let mut rows = query.query([])?;
        let mut lines = Vec::new();
        while let Some(row) = rows.next()? {
            let mut line = Vec::new();
            for (i, column) in columns.iter().enumerate() {
                line.push(match row.get_ref(i)? {
                    // 提醒对象存成 JSON，两版的空格写法不同
                    ValueRef::Text(raw) if column == "targets" => {
                        serde_json::from_slice::<Value>(raw)?.to_string()
                    }
                    ValueRef::Text(raw) => format!("{:?}", std::str::from_utf8(raw)?),
                    ValueRef::Integer(n) => (n as f64).to_string(),
                    other => format!("{other:?}").replace("Real(", "").replace(')', ""),
                });
            }
            lines.push(line.join(" | "));
        }
        lines.sort();
        all.insert(table, lines);
    }
    Ok(all)
}

#[test]
fn databases_from_the_python_edition_are_recovered_and_upgraded() -> Test {
    let raw = RAW;
    let folder = tempfile::tempdir()?;
    let [chat, card, mem] = restore(folder.path(), "before", "wal")?;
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
        assert_eq!(
            history.turns[0].content,
            json!([
                {"type":"text","text":"#1 甲：测试图片"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}
            ])
        );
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
    for (path, name) in [(&chat, "chat"), (&card, "cards"), (&mem, "memory")] {
        let want = Connection::open_in_memory()?;
        want.execute_batch(&script("after", name)?)?;
        let (want, mut got) = (tables(&want)?, tables(&Connection::open(path)?)?);
        // Python 版没有的表：升级后要有，还是空的。
        if name == "chat" {
            assert_eq!(got.remove("emoji_notes"), Some(vec![]));
        }
        assert!(want.keys().eq(got.keys()), "{name} 的表不一样");
        for (table, rows) in &want {
            assert_eq!(rows, &got[table], "{name}.{table}");
        }
    }
    let [path, old_cards, old_memory] = restore(folder.path(), "legacy", "delete")?;
    {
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
        assert_eq!(db.load_msgmap(5)?, BTreeMap::from([(3, 333), (9, 999)]));
        let cards = CardStore::open(&old_cards)?;
        assert_eq!(
            cards
                .connection()
                .query_row("SELECT merged FROM card_versions", [], |r| r
                    .get::<_, i64>(0))?,
            0
        );
        let memory = MemoryStore::open(&old_memory)?;
        assert_eq!(memory.get(1, 1)?.unwrap().origin, None);
        assert_eq!(memory.dm_get(11, 1)?.unwrap().shared_as, None);
    }
    Ok(())
}
