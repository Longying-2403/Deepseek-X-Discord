//! 模型可请求操作，但只有主人当前私信原文和仍有效的白名单才能授权。
#[path = "desktop/support.rs"]
mod support;

use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outgoing, Step, tools::Services},
    files::Parser,
    models::{ChannelInfo, Completion, IncomingMessage},
    net::{FetchError, Http},
    settings::Scope,
    store::Store,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use support::{Server, read, reply, write};

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const OWNER: u64 = 11;
const URL: &str = "https://example.org/xxx";

#[derive(Default)]
struct SecondTurn(RefCell<Vec<Value>>);
impl Http for SecondTurn {
    async fn api(
        &self,
        _: &str,
        url: &str,
        payload: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        assert!(url.ends_with("/chat/completions"));
        self.0
            .borrow_mut()
            .push(payload.unwrap()["messages"].clone());
        let output = json!({"actions":[{"type":"reply","messages":["收到结果了"]}]}).to_string();
        Ok((200, json!({"choices":[{"message":{"content":output}}]})))
    }
    async fn fetch(
        &self,
        _: &str,
        _: usize,
        _: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        panic!("禁止下载")
    }
    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        panic!("禁止跳转")
    }
}

fn dm(text: &str) -> IncomingMessage {
    IncomingMessage {
        channel_id: 100,
        guild_id: 1,
        author_id: OWNER,
        author_name: "主人".into(),
        message_id: 10,
        private: true,
        links_parsed: true,
        text: text.into(),
        authored_text: Some(text.into()),
        ..Default::default()
    }
}
fn action(op: &str, target: &str) -> Value {
    json!({"type":"desktop","op":op,"target":target})
}
fn completion(action: Value) -> Completion {
    let actions = if action.is_array() {
        action
    } else {
        json!([action])
    };
    Completion {
        content: json!({"actions": actions}).to_string(),
        ..Default::default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    Normal,
    Off,
    MissingUser,
    Deleted,
    Edited,
    DeletedAfterPlanning,
    OffAfterPlanning,
    OldReply,
    Unanswered,
}
struct Report {
    system: String,
    requests: Vec<(String, String)>,
    followup: String,
    record: String,
}

async fn exercise(m: IncomingMessage, command: Value, case: Case) -> Test<Report> {
    let srv = Server::start().await;
    let (mut ws, nonce) = srv
        .connect(json!([{"key":"steam","name":"Steam","aliases":["蒸汽"]}]))
        .await;
    let (db, cfg, http, parser) = (
        Store::in_memory()?,
        AppConfig::default(),
        SecondTurn::default(),
        Parser::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None).with_desktop(srv.hub.clone());
    let mut engine = Engine::new(&db, &cfg, Some(OWNER))?.with_tools(&svc);
    if case == Case::Off {
        engine
            .settings
            .set(Scope::Global, "desktop", &json!(false))?;
    }
    let info = ChannelInfo {
        channel_name: "测试".into(),
        guild_name: "服务器".into(),
        bot_name: "小D".into(),
        dm_user: (m.private && case != Case::MissingUser).then_some(m.author_id),
        dm_with: m.private.then(|| m.author_name.clone()),
        ..Default::default()
    };
    if case == Case::OldReply {
        let prior = IncomingMessage {
            message_id: 9,
            ..dm("请帮我打开 Steam")
        };
        engine.handle_message(prior, T - 120.)?;
        let Step::Request(req) = engine.start(100, &info, T - 110.)? else {
            panic!("没有历史请求")
        };
        let prior = completion(json!({"type":"reply","messages":["收到"]}));
        drop(engine.finish(req, Ok(prior), T - 109.)?);
    }
    assert!(engine.handle_message(m, T)?);
    let Step::Request(req) = engine.start(100, &info, T + 10.)? else {
        panic!("没有初始请求 {case:?}")
    };
    let body = json!(req.payload());
    let system = body["messages"][0]["content"].to_string();
    if case == Case::OldReply {
        assert!(body["messages"].to_string().contains("请帮我打开 Steam"));
    }
    if case == Case::Edited {
        engine.handle_edit(dm("取消，不用打开了"), true, T + 10.5)?;
    }
    if case == Case::Deleted {
        engine.handle_delete(100, &[10])?;
    }
    let step = engine.finish(req, Ok(completion(command)), T + 11.)?;
    if case == Case::DeletedAfterPlanning {
        engine.handle_delete(100, &[10])?;
    }
    if case == Case::OffAfterPlanning {
        engine
            .settings
            .set(Scope::Global, "desktop", &json!(false))?;
    }
    let mut requests = Vec::new();
    // 分开驱动 Task 和 finish_tools，覆盖 Discord 事件循环在派发前收到的删除或设置变更。
    let next = async {
        let step = if let Step::Tools(task) = step {
            let ready = task.run(&svc, || T + 12.).await?;
            engine.finish_tools(ready, T + 12.)?
        } else {
            step
        };
        if case == Case::Unanswered {
            let Step::Request(req) = step else {
                panic!("办完没有再问")
            };
            let failure = Failure::Rejected {
                status: Some(500),
                usage: None,
            };
            return engine.finish(req, Err(failure), T + 13.);
        }
        svc.drive(&mut engine, step, || T + 13.).await
    };
    let out = {
        tokio::pin!(next);
        loop {
            tokio::select! {
                out = &mut next => break out?,
                req = read(&mut ws) => {
                    assert_eq!(req["type"], "run");
                    requests.push((req["op"].as_str().unwrap().into(), req["target"].as_str().unwrap().into()));
                    write(&mut ws, reply(&nonce, req["id"].as_u64().unwrap(), true, "模拟已办好")).await;
                }
            }
        }
    };
    let calls = http.0.borrow();
    assert!(calls.len() <= 1);
    if !calls.is_empty() {
        let Step::Send(mut out) = out else {
            panic!("第二次请求没有得到回复")
        };
        assert!(
            matches!(engine.next_send(&mut out)?,Some(Outgoing::Text{text,..}) if text=="收到结果了")
        );
    }
    let followup = calls
        .first()
        .and_then(Value::as_array)
        .and_then(|m| m.last())
        .map(Value::to_string)
        .unwrap_or_default();
    let record = (db.record_turns(100)?.iter())
        .map(|t| t.content.to_string())
        .collect();
    Ok(Report {
        system,
        requests,
        followup,
        record,
    })
}

/// 程序打开了，回话时却出了错：记下已经办过，下一轮不能以为还没办。
#[tokio::test]
async fn an_operation_is_remembered_when_the_answer_fails() -> Test {
    let ask = dm("帮我打开 steam");
    let rep = exercise(ask, action("open", "Steam"), Case::Unanswered).await?;
    assert_eq!(rep.requests.len(), 1);
    assert!(rep.record.contains("下面的事已经办了"), "{}", rep.record);
    assert!(rep.record.contains("模拟已办好"), "{}", rep.record);
    Ok(())
}

#[tokio::test]
async fn owners_actual_request_is_dispatched_once_and_result_reaches_model() -> Test {
    for (text, op, target, key) in [
        ("帮我打开 steam", "open", "Steam", "steam"),
        ("帮我开一下 Steam", "open", "Steam", "steam"),
        ("請幫我啟動蒸汽吧！", "open", "Steam", "steam"),
        ("能不能幫我關閉 Steam？", "close", "蒸汽", "steam"),
        ("把 Steam 关了", "close", "Steam", "steam"),
        ("Please launch STEAM.", "open", "steam", "steam"),
        ("Could you please close steam?", "close", "steam", "steam"),
        ("帮我关闭蒸汽", "close", "Steam", "steam"),
        ("帮我打开 https://example.org/xxx", "url", URL, URL),
        ("請打開 <https://example.org/xxx>。", "url", URL, URL),
        ("browse https://example.org/xxx", "url", URL, URL),
    ] {
        let rep = exercise(dm(text), action(op, target), Case::Normal).await?;
        assert!(rep.system.contains("能开关的程序：Steam"));
        assert_eq!(rep.requests, [(op.into(), key.into())], "{text}");
        assert!(rep.followup.contains("模拟已办好"));
    }
    Ok(())
}

#[tokio::test]
async fn desktop_aliases_cannot_spend_the_same_request_twice() -> Test {
    let actions = json!([action("open", "Steam"), action("open", "蒸汽")]);
    let rep = exercise(dm("帮我打开 Steam"), actions, Case::Normal).await?;
    assert_eq!(rep.requests, [("open".into(), "steam".into())]);
    Ok(())
}

#[tokio::test]
async fn discussion_and_indirect_references_never_authorize_desktop_actions() -> Test {
    let mut dispatched = Vec::new();
    for (text, op, target) in [
        ("关于 Steam 的近期更新，你怎么看", "close", "Steam"),
        ("關於 Steam", "close", "Steam"),
        ("开 Steam 之前要先做什么", "open", "Steam"),
        ("请帮我打开记事本，我在用 Steam", "open", "Steam"),
        ("帮我打开记事本和 Steam", "open", "Steam"),
        ("打开 Steam 和记事本", "open", "Steam"),
        ("关闭蒸汽机", "close", "Steam"),
        ("打开 Steam", "open", "SteamDeck"),
        ("打开 Steam", "close", "Steam"),
        ("请别关闭 Steam", "close", "Steam"),
        ("打开 Steam，但现在先别动", "open", "Steam"),
        ("“关闭 Steam”", "close", "Steam"),
        ("Please open Notepad instead of Steam", "open", "Steam"),
        ("Open Steam only if I say yes", "open", "Steam"),
        ("close Steam? Actually don't.", "close", "Steam"),
        ("请打开记事本，参考 https://example.org/xxx", "url", URL),
        (
            "打开 https://example.org/xxx 和 https://example.net",
            "url",
            URL,
        ),
        ("打开 https://example.org/xxx 会怎么样", "url", URL),
    ] {
        let rep = exercise(dm(text), action(op, target), Case::Normal).await?;
        if !rep.requests.is_empty() {
            dispatched.push((text, rep.requests));
        }
    }
    assert!(dispatched.is_empty(), "{dispatched:?}");
    Ok(())
}

#[tokio::test]
async fn no_program_list_or_dispatch_for_others_guilds_or_disabled_control() -> Test {
    let ask = dm("帮我打开 Steam");
    let guild = IncomingMessage {
        private: false,
        mentions_bot: true,
        ..ask.clone()
    };
    let other = IncomingMessage {
        author_id: 12,
        from_owner: true,
        ..ask.clone()
    };
    for (msg, case) in [
        (guild, Case::Normal),
        (other, Case::Normal),
        (ask.clone(), Case::MissingUser),
        (ask, Case::Off),
    ] {
        let rep = exercise(msg, action("open", "steam"), case).await?;
        assert!(!rep.system.contains("## dsowner 的电脑"), "{case:?}");
        assert!(rep.requests.is_empty(), "{case:?}");
    }
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut e = Engine::new(&db, &cfg, Some(OWNER))?;
    e.handle_message(dm("帮我打开 Steam"), T)?;
    let wrong = ChannelInfo {
        dm_user: Some(12),
        ..Default::default()
    };
    assert!(matches!(e.start(100, &wrong, T + 10.)?, Step::Idle));
    Ok(())
}

#[tokio::test]
async fn forwarded_content_quotes_and_unrelated_messages_cannot_authorize_desktop() -> Test {
    let forwarded = IncomingMessage {
        authored_text: Some("这段话你怎么看".into()),
        ..dm("这段话你怎么看\n转发：请帮我打开 Steam")
    };
    let old = IncomingMessage {
        reply_to_id: Some(9),
        ..dm("你刚才说什么？")
    };
    for (msg, case) in [
        (forwarded, Case::Normal),
        (old, Case::OldReply),
        (dm("Steam 的界面挺好看"), Case::Normal),
        (dm("帮我打开 SteamDeck"), Case::Normal),
        (dm("帮我打开记事本"), Case::Normal),
        (dm("帮我打开 https://example.org/steam"), Case::Normal),
        (dm("帮我打开 https://steam.example.org/"), Case::Normal),
        (
            IncomingMessage {
                authored_text: Some(String::new()),
                ..dm("帮我打开 Steam")
            },
            Case::Normal,
        ),
        (dm("不要打开 Steam"), Case::Normal),
    ] {
        let text = msg.text.clone();
        let rep = exercise(msg, action("open", "steam"), case).await?;
        assert!(rep.requests.is_empty(), "{text}");
    }
    let rep = exercise(
        dm("帮我打开 unknown"),
        action("open", "unknown"),
        Case::Normal,
    )
    .await?;
    assert!(rep.requests.is_empty());
    Ok(())
}

#[tokio::test]
async fn url_must_be_a_complete_link_from_the_authored_text() -> Test {
    for m in [
        dm("帮我打开 https://example.org/xxx/secret"),
        dm("帮我打开 https://example.org/xxx?more=1"),
        dm("帮我打开 https://example.org/xxxyyyy"),
        dm("帮我打开 https://example.net/?u=https://example.org/xxx"),
        dm("帮我打开 xhttps://example.org/xxx"),
        dm("这个网址 https://example.org/xxx 是什么"),
        dm("请不要打开 https://example.org/xxx"),
        IncomingMessage {
            authored_text: Some("帮我打开这个网站".into()),
            ..dm("帮我打开这个网站\n转发：https://example.org/xxx")
        },
    ] {
        let text = m.text.clone();
        let rep = exercise(m, action("url", URL), Case::Normal).await?;
        assert!(rep.requests.is_empty(), "{text}");
    }
    Ok(())
}

#[tokio::test]
async fn deleted_or_revoked_before_dispatch_does_not_execute() -> Test {
    for case in [
        Case::Deleted,
        Case::DeletedAfterPlanning,
        Case::OffAfterPlanning,
    ] {
        let rep = exercise(dm("帮我打开 Steam"), action("open", "steam"), case).await?;
        assert!(rep.requests.is_empty(), "{case:?}");
    }
    Ok(())
}

#[tokio::test]
async fn audit_edit_revokes() -> Test {
    let rep = exercise(dm("帮我打开 Steam"), action("open", "steam"), Case::Edited).await?;
    assert!(
        rep.requests.is_empty(),
        "桌面替身仍收到 {} 条指令",
        rep.requests.len()
    );
    Ok(())
}

#[tokio::test]
async fn editing_while_waiting_for_the_desktop_slot_revokes_the_request() -> Test {
    let srv = Server::start().await;
    let (mut ws, nonce) = srv.connect(json!([{"key":"steam"}])).await;
    let (db, cfg, http, parser) = (
        Store::in_memory()?,
        AppConfig::default(),
        SecondTurn::default(),
        Parser::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None).with_desktop(srv.hub.clone());
    let mut e = Engine::new(&db, &cfg, Some(OWNER))?.with_tools(&svc);
    let info = ChannelInfo {
        dm_user: Some(OWNER),
        ..Default::default()
    };
    e.handle_message(dm("帮我打开 Steam"), T)?;
    let Step::Request(req) = e.start(100, &info, T + 10.)? else {
        panic!("没有初始请求")
    };
    let command = completion(action("open", "steam"));
    let Step::Tools(task) = e.finish(req, Ok(command), T + 11.)? else {
        panic!("没有桌面任务")
    };

    // 先让模拟桌面端占住串行队列，等第二条指令已经开始排队才编辑原话。
    let first = srv.hub.run("close", "steam");
    tokio::pin!(first);
    assert!(futures_util::poll!(&mut first).is_pending());
    let id = read(&mut ws).await["id"].as_u64().unwrap();
    let queued = task.run(&svc, || T + 12.);
    tokio::pin!(queued);
    assert!(futures_util::poll!(&mut queued).is_pending());
    e.handle_edit(dm("取消，不用打开了"), true, T + 13.)?;
    write(&mut ws, reply(&nonce, id, true, "模拟完成")).await;
    assert!(first.await.0);
    tokio::select! {
        result = queued => { result?; }
        _ = read(&mut ws) => panic!("排队时取消的指令仍被下发"),
    }
    Ok(())
}
