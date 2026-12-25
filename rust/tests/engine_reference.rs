//! 整轮对话回放：同样的消息和模型回答，逐轮核对发出的请求、发到频道的内容、记下的历史和用量。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Step},
    models::{ChannelInfo, Completion, IncomingMessage, Usage},
    settings::Scope,
    store::Store,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

mod reference;

const T0: f64 = 1_791_374_400.;
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// 一轮里先后收到的消息（编号、内容、是不是 @ 它），和模型依次给出的回答。
#[derive(Deserialize)]
struct Batch(Vec<(u64, String, bool)>, Vec<String>);

#[derive(Deserialize)]
struct Case {
    private: bool,
    defaults: Map<String, Value>,
    author: u64,
    batches: Vec<Batch>,
}

#[test]
fn conversations_match_the_reference() {
    let mut number = 0;
    let cases = reference::recompute(&reference::load("engine"), |row| {
        let case = serde_json::from_value(row.clone()).unwrap();
        let actual = replay(row, case).unwrap_or_else(|e| panic!("场景 {number}：{e}"));
        number += 1;
        actual
    });
    reference::settle("engine", cases);
}

fn replay(row: &Value, case: Case) -> Test<Value> {
    let mut cfg = AppConfig::default();
    cfg.defaults.extend(case.defaults);
    cfg.bot.timezone = "UTC".into();
    let db = Store::in_memory()?;
    let mut engine = Engine::new(&db, &cfg, Some(7))?.with_roll(|| 0.5);
    engine
        .settings
        .set(Scope::Guild(1), "persona", &json!("服务器设定"))?;
    db.set_dm_prompt(case.author as i64, 1, "我的偏好 <测试>")?;
    let info = ChannelInfo {
        guild_name: "测试服".into(),
        channel_name: "闲聊".into(),
        bot_name: "小D".into(),
        stickers: vec!["笑脸".into()],
        dm_with: case.private.then(|| "阿明".into()),
        dm_user: case.private.then_some(case.author),
        ..Default::default()
    };
    let mut calls = Vec::new();
    let mut sent = Vec::new();
    let mut reactions = Vec::new();
    let mut stickers = Vec::new();
    for (j, Batch(inputs, outputs)) in case.batches.into_iter().enumerate() {
        let now = T0 + j as f64 * 90.;
        for (message_id, text, mentions_bot) in inputs {
            engine.handle_message(
                IncomingMessage {
                    message_id,
                    text,
                    mentions_bot,
                    channel_id: 100,
                    guild_id: 1,
                    author_id: case.author,
                    author_name: "阿明".into(),
                    private: case.private,
                    ..Default::default()
                },
                now,
            )?;
        }
        let mut outputs = outputs.into_iter();
        let at = now + if case.private { 3. } else { 0. };
        let mut step = engine.start(100, &info, at)?;
        loop {
            match step {
                Step::Idle => break,
                Step::WaitUntil(t) => panic!("第 {j} 轮意外等待到 {t}"),
                Step::Request(req) => {
                    calls.push(json!(req.payload()));
                    let content = outputs.next().ok_or(format!("第 {j} 轮多问了一次模型"))?;
                    step = engine.finish(
                        req,
                        Ok(Completion {
                            content,
                            reasoning: Some("想了一下".into()),
                            finish_reason: Some("stop".into()),
                            usage: Usage {
                                prompt_tokens: 1000,
                                hit: 900,
                                miss: 100,
                                output: 30,
                                reasoning: 0,
                                estimated: false,
                            },
                        }),
                        at,
                    )?;
                }
                Step::Tools(_) => panic!("纯对话回放不应访问外部工具"),
                Step::Send(mut out) => {
                    while let Some(action) = engine.next_send(&mut out)? {
                        match action {
                            Outgoing::Text {
                                text,
                                reply_to,
                                ping,
                            } => sent.push((text, reply_to, ping)),
                            Outgoing::Sticker {
                                name,
                                reply_to,
                                ping,
                            } => stickers.push((name, reply_to, ping)),
                            Outgoing::React { message_id, emoji } => {
                                reactions.push((message_id, emoji))
                            }
                            Outgoing::File { .. } | Outgoing::Card { .. } => {
                                panic!("额外的附件或确认卡")
                            }
                        }
                        engine.acknowledge(&mut out, true)?;
                    }
                    break;
                }
            }
        }
        assert!(outputs.next().is_none(), "第 {j} 轮少问了一次模型");
    }
    let history: Vec<_> = db
        .record_turns(100)?
        .into_iter()
        .map(|t| (t.role, t.content))
        .collect();
    let ledger = db
        .connection()
        .prepare("SELECT kind,outcome,hit,miss,output,reasoning,cost FROM usage ORDER BY id")?
        .query_map([], |r| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, u64>(3)?,
                r.get::<_, u64>(4)?,
                r.get::<_, u64>(5)?,
                r.get::<_, f64>(6)?
            ]))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "private": case.private,
        "defaults": row["defaults"],
        "author": case.author,
        "batches": row["batches"],
        "calls": calls,
        "history": history,
        "sent": sent,
        "reactions": reactions,
        "stickers": stickers,
        "ledger": ledger,
    }))
}
