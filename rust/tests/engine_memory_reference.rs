//! 带记忆的整轮回放：核对发出的请求、发到频道的内容、谁看得到哪些记忆，以及写进三个库的内容。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Step},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage, Usage},
    store::{CardStore, MemoryStore, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};

mod reference;

const T: f64 = 1_791_374_400.;
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Case {
    private: bool,
    mode: String,
    batches: Vec<Vec<String>>,
    card_text: String,
}

#[test]
fn memory_matches_the_reference() {
    let mut number = 0;
    let cases = reference::recompute(&reference::load("engine_memory"), |row| {
        let case = serde_json::from_value(row.clone()).unwrap();
        let actual = replay(row, case).unwrap_or_else(|e| panic!("场景 {number}：{e}"));
        number += 1;
        actual
    });
    reference::settle("engine_memory", cases);
}

fn replay(row: &Value, c: Case) -> Test<Value> {
    let mut cfg = AppConfig::default();
    cfg.bot.timezone = "UTC".into();
    if c.mode == "disabled" {
        for key in ["cards", "long_memory", "dm_memory"] {
            cfg.defaults.insert(key.into(), Value::Bool(false));
        }
    }
    if c.mode == "short" {
        cfg.engine.memory_prompt_chars = 3;
        cfg.engine.dm_memory_prompt_chars = 3;
    }
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let memory = MemoryStore::in_memory()?;
    let mut e = Engine::new(&db, &cfg, Some(7))?.with_memory(&cards, &memory, T)?;
    let grouped = c.mode == "group";
    let scope = if grouped { -1 } else { 1 };
    if grouped {
        db.join_group(1, scope, T)?;
        db.join_group(2, scope, T)?;
        e.set_place(
            300,
            ChannelPlace {
                guild_id: 2,
                public: true,
                name: "大厅".into(),
                ..Default::default()
            },
            "乙服",
        )?;
    }
    let info = ChannelInfo {
        guild_name: "测试服".into(),
        channel_name: "闲聊".into(),
        bot_name: "小D".into(),
        dm_user: c.private.then_some(11),
        dm_with: c.private.then(|| "阿明".into()),
        ..Default::default()
    };
    db.set_dm_home(11, 1, Some(if c.private { 100 } else { 200 }))?;
    cards.put(scope, 11, "阿明", &c.card_text, "command", T - 5.)?;
    memory.add(
        scope,
        "定期练琴",
        "chat",
        T - 4.,
        Some(if grouped { 2 } else { 1 }),
    )?;
    if c.mode == "short" {
        memory.add(scope, "新的长期记忆", "chat", T - 3., Some(1))?;
    }
    memory.dm_add(11, "会弹吉他", false, "chat", T - 2.)?;
    memory.dm_add(11, "私人日记", true, "chat", T - 1.)?;
    memory.dm_share(11, 1, Some("小明"))?;
    let mut calls = Vec::new();
    let mut sent = Vec::new();
    let mut reactions = Vec::new();
    for (i, batch) in c.batches.into_iter().enumerate() {
        let mut replies = batch.into_iter();
        let now = T + 90. * i as f64;
        e.handle_message(
            IncomingMessage {
                guild_id: 1,
                channel_id: 100,
                message_id: 501 + i as u64,
                author_id: 11,
                author_name: "阿明".into(),
                text: "还记得吗".into(),
                mentions_bot: true,
                private: c.private,
                ..Default::default()
            },
            now,
        )?;
        let at = if c.private { now + 3. } else { now };
        let mut step = e.start(100, &info, at)?;
        loop {
            match step {
                Step::Idle => break,
                Step::WaitUntil(_) => panic!("第 {i} 轮意外等待"),
                Step::Request(req) => {
                    calls.push(json!(req.payload()));
                    let content = replies.next().ok_or(format!("第 {i} 轮多问了一次模型"))?;
                    let result = Completion {
                        content,
                        reasoning: Some("想了一下".into()),
                        finish_reason: Some("stop".into()),
                        usage: Usage {
                            prompt_tokens: 1000,
                            hit: 900,
                            miss: 100,
                            output: 30,
                            ..Default::default()
                        },
                    };
                    step = e.finish(req, Ok(result), at)?;
                }
                Step::Tools(_) => panic!("纯记忆回放不应访问外部工具"),
                Step::Send(mut out) => {
                    while let Some(a) = e.next_send(&mut out)? {
                        match a {
                            Outgoing::Text {
                                text,
                                reply_to,
                                ping,
                            } => sent.push((text, reply_to, ping)),
                            Outgoing::React { message_id, emoji } => {
                                reactions.push((message_id, emoji))
                            }
                            _ => panic!("第 {i} 轮有意外的动作"),
                        }
                        e.acknowledge(&mut out, true)?;
                    }
                    break;
                }
            }
        }
        assert!(replies.next().is_none(), "第 {i} 轮少问了一次模型");
    }
    let history: Vec<_> = db
        .record_turns(100)?
        .into_iter()
        .map(|t| (t.role, t.content))
        .collect();
    let long: Vec<_> = memory
        .entries(scope)?
        .into_iter()
        .map(|m| (m.no, m.text, m.origin))
        .collect();
    let personal: Vec<_> = memory
        .dm_entries(11)?
        .into_iter()
        .map(|m| (m.no, m.text, m.sensitive, m.shared_as))
        .collect();
    Ok(json!({
        "private": c.private,
        "mode": c.mode,
        "batches": row["batches"],
        "card_text": c.card_text,
        "calls": calls,
        "history": history,
        "sent": sent,
        "reactions": reactions,
        "attachments": db.dm_memory_turns(None, None)?,
        "card": cards.get(scope, 11)?.unwrap().text,
        "long": long,
        "personal": personal,
    }))
}
