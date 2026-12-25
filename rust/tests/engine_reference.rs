//! 以相同的输入驱动两个离线引擎，逐轮核对发出的请求与最终副作用。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Step},
    models::{ChannelInfo, Completion, IncomingMessage, Usage},
    settings::Scope,
    store::Store,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const T0: f64 = 1_791_374_400.;
type Test = Result<(), Box<dyn std::error::Error>>;
#[derive(Deserialize)]
struct Batch(Vec<(u64, String, bool)>, Vec<String>);

#[derive(Deserialize)]
struct Case {
    private: bool,
    defaults: Map<String, Value>,
    author: u64,
    batches: Vec<Batch>,
    calls: Vec<Value>,
    history: Vec<(String, Value)>,
    sent: Vec<(String, Option<u64>, bool)>,
    reactions: Vec<(u64, String)>,
    stickers: Vec<(String, Option<u64>, bool)>,
    ledger: Vec<Value>,
}

#[test]
fn python_reference() -> Test {
    let Some(path) = std::env::var_os("DSBOT_ENGINE_CASES") else {
        return Ok(());
    };
    let cases: Vec<Case> = serde_json::from_slice(&std::fs::read(path)?)?;
    let count = cases.len();
    let mut requests = 0;
    for (i, case) in cases.into_iter().enumerate() {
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
        let mut sent = Vec::new();
        let mut reactions = Vec::new();
        let mut stickers = Vec::new();
        let mut calls = case.calls.into_iter();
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
                    Step::WaitUntil(t) => panic!("场景 {i} 意外等待到 {t}"),
                    Step::Request(req) => {
                        let expected = calls.next().expect("额外模型请求");
                        let actual = json!(req.payload());
                        if expected != actual {
                            for field in expected.as_object().unwrap().keys() {
                                if field == "messages" {
                                    for (k, m) in
                                        expected["messages"].as_array().unwrap().iter().enumerate()
                                    {
                                        let got = &actual["messages"][k];
                                        if m != got {
                                            let want = m["content"].as_str().unwrap_or_default();
                                            let found = got["content"].as_str().unwrap_or_default();
                                            let pos = want
                                                .chars()
                                                .zip(found.chars())
                                                .take_while(|(a, b)| a == b)
                                                .count();
                                            panic!("场景 {i} 第 {j} 轮消息 {k} 从第 {pos} 字不同");
                                        }
                                    }
                                }
                                assert_eq!(
                                    expected[field], actual[field],
                                    "场景 {i} 第 {j} 轮字段 {field}"
                                );
                            }
                            panic!("额外的请求字段");
                        }
                        requests += 1;
                        step = engine.finish(
                            req,
                            Ok(Completion {
                                content: outputs.next().unwrap(),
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
            assert!(outputs.next().is_none(), "场景 {i} 第 {j} 轮遗漏请求");
        }
        assert!(calls.next().is_none());
        assert_eq!(sent, case.sent, "场景 {i}");
        assert_eq!(reactions, case.reactions, "场景 {i}");
        assert_eq!(stickers, case.stickers, "场景 {i}");
        let history = db
            .record_turns(100)?
            .into_iter()
            .map(|t| (t.role, t.content))
            .collect::<Vec<_>>();
        assert_eq!(history, case.history, "场景 {i}");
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
        assert_eq!(ledger, case.ledger, "场景 {i}");
    }
    println!("{count} 组对话、{requests} 次请求、发送动作、历史和用量一致");
    Ok(())
}
