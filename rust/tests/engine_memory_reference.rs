//! 和 Python 对照整轮请求、实际发送、记忆可见范围和持久化结果。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Step},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage, Usage},
    store::{CardStore, MemoryStore, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};

const T: f64 = 1_791_374_400.;
#[derive(Deserialize)]
struct Case {
    private: bool,
    mode: String,
    batches: Vec<Vec<String>>,
    card_text: String,
    calls: Vec<Value>,
    history: Vec<(String, Value)>,
    sent: Vec<(String, Option<u64>, bool)>,
    reactions: Vec<(u64, String)>,
    attachments: Vec<(i64, i64, i64, String)>,
    card: String,
    long: Vec<(i64, String, Option<i64>)>,
    personal: Vec<(i64, String, bool, Option<String>)>,
}

fn compare(actual: &Value, expected: &Value, case: usize, batch: usize) {
    if actual == expected {
        return;
    }
    // 只报告位置，不把整轮提示词打到 CI 日志。
    for (i, msg) in expected["messages"].as_array().unwrap().iter().enumerate() {
        let got = &actual["messages"][i];
        if got != msg {
            let a = got["content"].as_str().unwrap_or_default();
            let b = msg["content"].as_str().unwrap_or_default();
            let matched = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
            panic!(
                "场景 {case} 批次 {batch} 请求的第 {i} 条消息有差异，从第 {} 个字符开始",
                matched + 1
            );
        }
    }
    panic!("场景 {case} 批次 {batch} 请求参数有差异");
}

#[test]
fn python_memory_reference() -> Result<(), Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("DSBOT_ENGINE_MEMORY_CASES") else {
        return Ok(());
    };
    let cases: Vec<Case> = serde_json::from_slice(&std::fs::read(path)?)?;
    let count = cases.len();
    let mut calls = 0;
    for (case, c) in cases.into_iter().enumerate() {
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
        let mut sent = Vec::new();
        let mut reactions = Vec::new();
        let mut expected = c.calls.into_iter();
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
                    Step::WaitUntil(_) => panic!("场景 {case} 意外等待"),
                    Step::Request(req) => {
                        let actual = json!(req.payload());
                        compare(&actual, &expected.next().expect("额外请求"), case, i);
                        calls += 1;
                        let result = Completion {
                            content: replies.next().expect("模型调用次数过多"),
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
                                _ => panic!("场景 {case} 意外动作"),
                            }
                            e.acknowledge(&mut out, true)?;
                        }
                        break;
                    }
                }
            }
            assert!(replies.next().is_none(), "场景 {case} 处理意外停止");
        }
        assert!(expected.next().is_none());
        assert_eq!(sent, c.sent, "场景 {case}");
        assert_eq!(reactions, c.reactions, "场景 {case}");
        let history: Vec<_> = db
            .record_turns(100)?
            .into_iter()
            .map(|t| (t.role, t.content))
            .collect();
        assert_eq!(history, c.history, "场景 {case}");
        assert_eq!(
            db.dm_memory_turns(None, None)?,
            c.attachments,
            "场景 {case}"
        );
        assert_eq!(cards.get(scope, 11)?.unwrap().text, c.card, "场景 {case}");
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
        assert_eq!(long, c.long, "场景 {case}");
        assert_eq!(personal, c.personal, "场景 {case}");
    }
    println!("{count} 组记忆、{calls} 次请求、发送动作、历史、来源及三库写入一致");
    Ok(())
}
