//! 用虚构接口从收消息走到待发送，检查工具可见范围、用量和第二次请求。
use dsbot::{
    config::AppConfig,
    engine::{
        Engine, Failure, Outgoing, Request, Step,
        tools::{Services, Task},
    },
    files::Parser,
    models::{ChannelInfo, ChatMessage, Completion, FileAttachment, IncomingMessage, Usage},
    net::{FetchError, Http},
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::{Value, json};
use std::{cell::RefCell, sync::Arc};

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";
#[derive(Default)]
struct Mock {
    calls: RefCell<Vec<(String, Value)>>,
    delayed_unusable_hits: bool,
    delayed_reply: bool,
}
impl Http for Mock {
    async fn api(
        &self,
        _: &str,
        url: &str,
        payload: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        self.calls
            .borrow_mut()
            .push((url.into(), payload.cloned().unwrap_or_default()));
        let body = if url.ends_with("/search") && self.delayed_unusable_hits {
            // 已发出并计费，但结果中没有可用网址，正常情况下会改用备用接口。
            tokio::task::yield_now().await;
            json!({"results":[{"title":"无网址"}]})
        } else if url.ends_with("/search") {
            json!({"results":[{"url":"https://example.org/guide","title":"交通","summary":"乘车安排"}]})
        } else if url.ends_with("/fetch") {
            json!({"content":"模拟网页的内容","title":"车站"})
        } else if url.ends_with("/chat/completions") && self.delayed_reply {
            tokio::task::yield_now().await;
            let answer = completion(json!([{"type":"reply","messages":["收到"]}]));
            json!({"choices":[{"message":{"content":answer.content}}],
                   "usage":{"prompt_tokens":19,"completion_tokens":4}})
        } else if url.ends_with("/chat/completions") {
            let count = self
                .calls
                .borrow()
                .iter()
                .filter(|(u, _)| u.ends_with("/chat/completions"))
                .count();
            let actions = if count == 1 {
                json!([{"type":"search","query":"班次"},{"type":"card","to":1,"text":"不准夹带写卡"},{"type":"dm_memory","op":"add","text":"不准夹带私信"}])
            } else {
                json!([{"type":"reply","messages":["看到了"]},{"type":"search","query":"禁止递归调用"}])
            };
            json!({"choices":[{"message":{"content":json!({"actions":actions}).to_string()}}]})
        } else {
            panic!("不应调用 {url}")
        };
        Ok((200, body))
    }
    async fn fetch(
        &self,
        _: &str,
        _: usize,
        _: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        panic!("不应下载附件")
    }
    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}
fn msg(id: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        guild_id: 1,
        channel_id: 100,
        author_id: 11,
        author_name: "甲".into(),
        mentions_bot: true,
        text: text.into(),
        ..Default::default()
    }
}
fn info() -> ChannelInfo {
    ChannelInfo {
        channel_name: "大厅".into(),
        bot_name: "小D".into(),
        guild_name: "甲服".into(),
        ..Default::default()
    }
}
fn task(step: Step<'_>) -> Box<Task<'_>> {
    let Step::Tools(task) = step else {
        panic!("预期工具任务")
    };
    task
}
fn request(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(req) = step else {
        panic!("预期模型请求")
    };
    req
}
fn completion(actions: Value) -> Completion {
    Completion {
        content: json!({"actions":actions}).to_string(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn drive_charges_a_submitted_request_once_with_estimated_or_actual_usage() -> Test {
    for cancel in [true, false] {
        let (db, cfg, parser) = (Store::in_memory()?, AppConfig::default(), Parser::default());
        let http = Mock {
            delayed_reply: true,
            ..Default::default()
        };
        let svc = Services::new(&http, &cfg, &parser, "test", None);
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
        e.handle_message(msg(1, "你好"), T)?;
        let start = e.start(100, &info(), T)?;
        let mut work = Box::pin(svc.drive(&mut e, start, || T + 1.));
        assert!(futures_util::poll!(&mut work).is_pending());
        // 替身已收到模型请求，尚未返回用量。
        assert_eq!(http.calls.borrow().len(), 1);
        let (outcome, usage) = if cancel {
            drop(work);
            assert!(db.record_turns(100)?.is_empty());
            let calls = http.calls.borrow();
            let payload = &calls[0].1;
            let messages: Vec<ChatMessage> = serde_json::from_value(payload["messages"].clone())?;
            let max_tokens = serde_json::from_value(payload["max_tokens"].clone())?;
            (
                "uncertain",
                dsbot::llm::estimate_usage(&messages, max_tokens),
            )
        } else {
            assert!(matches!(work.await?, Step::Send(_)));
            (
                "reply",
                Usage {
                    prompt_tokens: 19,
                    miss: 19,
                    output: 4,
                    ..Default::default()
                },
            )
        };
        assert_eq!(db.count_usage(DAY, 1, "mention")?, 1);
        let row: (String, u64, u64, u64, f64) = db.connection().query_row(
            "SELECT outcome,hit,miss,output,cost FROM usage WHERE channel_id=100",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        assert_eq!(
            row,
            (
                outcome.to_owned(),
                usage.hit,
                usage.miss,
                usage.output,
                cfg.pricing.cost(&usage, T + 1.)
            )
        );
    }
    Ok(())
}

/// 点歌的那句改了错字：照改过的重新问，不能说不知道是谁要点歌。
#[tokio::test(flavor = "current_thread")]
async fn fixing_a_typo_in_a_song_request_asks_again() -> Test {
    let (db, cfg, parser) = (Store::in_memory()?, AppConfig::default(), Parser::default());
    let http = Mock::default();
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let song = |name: &str| {
        Ok(completion(
            json!([{"type":"music","op":"play","query":name}]),
        ))
    };
    e.handle_message(msg(1, "放一首情天"), T)?;
    let r = request(e.start(100, &info(), T)?);
    e.handle_edit(msg(1, "放一首晴天"), true, T + 1.)?;
    assert!(matches!(e.finish(r, song("情天"), T + 2.)?, Step::Idle));
    let r = request(e.start(100, &info(), T + 2.)?);
    let body = json!(r.payload()).to_string();
    assert!(body.contains("放一首晴天") && !body.contains("情天"));
    task(e.finish(r, song("晴天"), T + 3.)?);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn second_chat_request_keeps_only_authorized_context_and_tool_actions() -> Test {
    let (db, cards, mem) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
    );
    db.switch_dm(900, 11, 1)?;
    mem.dm_add(11, "公开偏好", false, "user", T)?;
    mem.dm_add(11, "保密的地址", true, "user", T)?;
    let (cfg, http, parser) = (AppConfig::default(), Mock::default(), Parser::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?
        .with_memory(&cards, &mem, T)?
        .with_tools(&svc);
    e.handle_message(msg(1, "帮我查班次"), T)?;
    let start = e.start(100, &info(), T)?;
    let Step::Send(mut out) = svc.drive(&mut e, start, || T + 1.).await? else {
        panic!()
    };
    assert!(matches!(e.next_send(&mut out)?,Some(Outgoing::Text{text,..}) if text=="看到了"));
    let calls = http.calls.borrow();
    assert_eq!(calls.len(), 3);
    assert!(calls[1].0.ends_with("/search"));
    assert!(!calls[1].1.to_string().contains("公开偏好"));
    let second = calls[2].1["messages"].to_string();
    assert!(second.contains("公开偏好") && second.contains("乘车安排"));
    assert!(!second.contains("保密的地址") && !second.contains("不准夹带"));
    assert_eq!(db.count_usage(DAY, 1, "search")?, 1);
    let turns = db.record_turns(100)?;
    assert_eq!(turns.len(), 4);
    assert!(!turns[1].content.to_string().contains("不准夹带"));
    assert!(cards.get(1, 11)?.is_none());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn permission_changes_or_edited_source_prevent_second_request_but_not_tool_billing() -> Test {
    check_revocation(false).await
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_before_tool_dispatch_skips_search_and_quota() -> Test {
    check_revocation(true).await
}

async fn check_revocation(before_dispatch: bool) -> Test {
    for change in 0..3 {
        let (db, cards, mem) = (
            Store::in_memory()?,
            CardStore::in_memory()?,
            MemoryStore::in_memory()?,
        );
        db.switch_dm(900, 11, 1)?;
        mem.dm_add(11, "旧授权", false, "user", T)?;
        let (cfg, http, parser) = (AppConfig::default(), Mock::default(), Parser::default());
        let svc = Services::new(&http, &cfg, &parser, "test", None);
        let mut e = Engine::new(&db, &cfg, None)?
            .with_memory(&cards, &mem, T)?
            .with_tools(&svc);
        e.handle_message(msg(1, "搜一下"), T)?;
        let req = request(e.start(100, &info(), T)?);
        let step = e.finish(
            req,
            Ok(completion(json!([{"type":"search","query":"班次"}]))),
            T + 1.,
        )?;
        let revoke = |e: &mut Engine<'_>| -> Test {
            match change {
                0 => assert!(e.edit_dm_memory(11, 1, None, Some(true), T + 2.)?),
                1 => {
                    e.settings
                        .set(Scope::Guild(1), "web_search", &json!(false))?;
                }
                _ => {
                    e.handle_delete(100, &[1])?;
                }
            }
            Ok(())
        };
        if before_dispatch {
            revoke(&mut e)?;
        }
        let ready = task(step).run(&svc, || T + 2.).await?;
        if !before_dispatch {
            revoke(&mut e)?;
        }
        assert!(matches!(e.finish_tools(ready, T + 3.)?, Step::Idle));
        assert!(db.record_turns(100)?.is_empty());
        if before_dispatch {
            assert!(http.calls.borrow().is_empty(), "change={change}");
            assert_eq!(db.count_usage(DAY, 1, "search")?, 0);
            continue;
        }
        assert_eq!(db.count_usage(DAY, 1, "search")?, 1);
        let cost: f64 = db.connection().query_row(
            "SELECT cost FROM usage WHERE kind='search' AND outcome='search'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(cost, cfg.pricing.search_cost(1));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_while_searches_pending_keeps_each_charge_without_fallback() -> Test {
    let (db, cfg, parser) = (Store::in_memory()?, AppConfig::default(), Parser::default());
    let http = Mock {
        delayed_unusable_hits: true,
        ..Default::default()
    };
    let svc = Services::new(&http, &cfg, &parser, "test", Some("backup"));
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    e.handle_message(msg(1, "查班次和路线"), T)?;
    let req = request(e.start(100, &info(), T)?);
    let actions = json!([{"type":"search","query":"班次"},{"type":"search","query":"路线"}]);
    let step = e.finish(req, Ok(completion(actions)), T + 1.)?;
    let mut work = std::pin::pin!(task(step).run(&svc, || T + 2.));
    // 几个搜索同时发出。
    assert!(futures_util::poll!(&mut work).is_pending());
    assert_eq!(http.calls.borrow().len(), 2);
    e.handle_delete(100, &[1])?;
    let ready = work.await?;
    assert_eq!(http.calls.borrow().len(), 2, "撤回后不再换备用接口");
    assert!(matches!(e.finish_tools(ready, T + 3.)?, Step::Idle));
    assert_eq!(db.count_usage(DAY, 1, "search")?, 2);
    let cost: f64 = db.connection().query_row(
        "SELECT SUM(cost) FROM usage WHERE kind='search'",
        [],
        |row| row.get(0),
    )?;
    assert!((cost - cfg.pricing.search_cost(2)).abs() < 1e-12);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_initial_read_skips_attachment_and_link() -> Test {
    let (db, cfg, parser, http) = (
        Store::in_memory()?,
        AppConfig::default(),
        Parser::default(),
        Mock::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let mut m = msg(1, "https://example.org/");
    m.files.push(FileAttachment {
        filename: "message.txt".into(),
        size: 8,
        fetch: Some(Arc::new(|| panic!("撤回后不允许读附件"))),
        ..Default::default()
    });
    e.handle_message(m, T)?;
    let pending = task(e.start(100, &info(), T)?);
    e.handle_delete(100, &[1])?;
    let ready = pending.run(&svc, || T + 1.).await?;
    assert!(http.calls.borrow().is_empty());
    assert_eq!(db.count_usage(DAY, 1, "link")?, 0);
    assert!(matches!(e.finish_tools(ready, T + 2.)?, Step::Idle));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_attachment_waiting_for_download_slot_is_not_resumed() -> Test {
    let (db, cfg, parser, http) = (
        Store::in_memory()?,
        AppConfig::default(),
        Parser::default(),
        Mock::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let mut m = msg(1, "读一下");
    m.files.push(FileAttachment {
        filename: "message.txt".into(),
        size: 8,
        fetch: Some(Arc::new(|| {
            Box::pin(async {
                tokio::task::yield_now().await;
                panic!("下载槽位释放时原消息已撤回")
            })
        })),
        ..Default::default()
    });
    e.handle_message(m, T)?;
    let pending = task(e.start(100, &info(), T)?);
    let mut work = std::pin::pin!(pending.run(&svc, || T + 1.));
    assert!(futures_util::poll!(&mut work).is_pending());
    e.handle_delete(100, &[1])?;
    assert!(matches!(e.finish_tools(work.await?, T + 2.)?, Step::Idle));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn proactive_read_is_one_url_no_attachment_and_has_own_search_quota() -> Test {
    let (cfg, db, http, parser) = (
        AppConfig::default(),
        Store::in_memory()?,
        Mock::default(),
        Parser::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?
        .with_roll(|| 0.)
        .with_tools(&svc);
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let mut m = msg(1, "https://example.org/first https://example.org/second");
    m.mentions_bot = false;
    m.files.push(FileAttachment {
        filename: "笔记.txt".into(),
        size: 8,
        fetch: Some(Arc::new(|| panic!("主动回复不允许读附件"))),
        ..Default::default()
    });
    e.handle_message(m, T)?;
    let req = request(e.start(100, &info(), T + 60.)?);
    assert!(http.calls.borrow().is_empty());
    let step=e.finish(req,Ok(completion(json!([{"type":"read","to":1},{"type":"read","to":2},{"type":"search","query":"路线"},{"type":"search","query":"第二个搜索"}]))),T+61.)?;
    let ready = task(step).run(&svc, || T + 62.).await?;
    let next = request(e.finish_tools(ready, T + 63.)?);
    let body = json!(next.payload())["messages"].to_string();
    assert!(body.contains("模拟网页的内容") && body.contains("乘车安排"));
    assert_eq!(db.count_usage(DAY, 1, "link")?, 1);
    assert_eq!(db.count_usage(DAY, 1, "autosearch")?, 1);
    assert_eq!(db.count_usage(DAY, 1, "search")?, 0);
    let calls = http.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].1.to_string().contains("/first"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn nobody_called_so_a_search_still_runs_but_no_song_is_claimed_afterwards() -> Test {
    let (cfg, db, http, parser) = (
        AppConfig::default(),
        Store::in_memory()?,
        Mock::default(),
        Parser::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?
        .with_roll(|| 0.)
        .with_tools(&svc);
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let mut m = msg(1, "最近流行什么歌");
    m.mentions_bot = false;
    e.handle_message(m, T)?;
    let req = request(e.start(100, &info(), T + 60.)?);
    let song = json!({"type":"music","op":"play","query":"晴天"});
    let claim = json!({"type":"reply","messages":["放上了"]});
    // 一起写了搜索，搜索照办。
    let look = json!([{"type":"search","query":"流行歌"}, song, claim]);
    let step = e.finish(req, Ok(completion(look)), T + 61.)?;
    let ready = task(step).run(&svc, || T + 62.).await?;
    let req = request(e.finish_tools(ready, T + 63.)?);
    // 搜完也办不了点歌，不能说放上了。
    let step = e.finish(req, Ok(completion(json!([song, claim]))), T + 64.)?;
    assert!(matches!(step, Step::Idle));
    assert!(e.pending(100).is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn successful_reads_follow_history_and_edited_sources_are_read_again() -> Test {
    let (cfg, db, http, parser) = (
        AppConfig::default(),
        Store::in_memory()?,
        Mock::default(),
        Parser::default(),
    );
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    e.handle_message(msg(1, "https://example.org/start"), T)?;
    let first = task(e.start(100, &info(), T)?);
    let ready = first.run(&svc, || T + 1.).await?;
    let req = request(e.finish_tools(ready, T + 2.)?);
    assert!(json!(req.payload()).to_string().contains("模拟网页的内容"));
    let reply = completion(json!([{"type":"reply","messages":["好"]}]));
    drop(e.finish(req, Ok(reply.clone()), T + 3.)?);
    e.handle_message(msg(2, "刚刚那条呢"), T + 8.)?;
    let req = request(e.start(100, &info(), T + 8.)?);
    drop(e.finish(req, Ok(reply), T + 9.)?);
    e.handle_edit(msg(1, "https://example.org/edited"), true, T + 10.)?;
    assert!(
        !db.record_turns(100)?[0]
            .content
            .to_string()
            .contains("模拟网页的内容")
    );
    let mut follow = msg(3, "现在再读");
    follow.reply_to_id = Some(1);
    e.handle_message(follow, T + 180.)?;
    let ready = task(e.start(100, &info(), T + 180.)?)
        .run(&svc, || T + 181.)
        .await?;
    let _next = request(e.finish_tools(ready, T + 182.)?);
    let calls = http.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].1.to_string().contains("/edited"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn edits_match_documents_by_origin_across_restart() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let http = Mock::default();
    let parser = Parser::default();
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let mut upload = msg(1, "https://example.org/a https://example.org/b");
    upload.files.push(FileAttachment {
        filename: "同名.exe".into(),
        size: 20,
        ..Default::default()
    });
    upload.attachment_ids = Some(vec![301]);
    e.handle_message(upload.clone(), T)?;
    let ready = task(e.start(100, &info(), T)?).run(&svc, || T + 1.).await?;
    let req = request(e.finish_tools(ready, T + 2.)?);
    let reply = completion(json!([{"type":"reply","messages":["看到了"]}]));
    drop(e.finish(req, Ok(reply), T + 3.)?);
    drop(e);
    let saved = || db.record_turns(100).unwrap()[0].content.to_string();
    assert_eq!(saved().matches("模拟网页的内容").count(), 2);
    assert!(saved().contains("读不了"));
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    upload.text = "改了字 https://example.org/b https://example.org/a".into();
    e.handle_edit(upload.clone(), true, T + 4.)?;
    assert_eq!(saved().matches("模拟网页的内容").count(), 2);
    // 两个页面同标题，先换掉第一项，再只更换同名同大小的附件。
    upload.text = "https://example.org/b https://example.org/c".into();
    e.handle_edit(upload.clone(), true, T + 5.)?;
    assert_eq!(saved().matches("模拟网页的内容").count(), 1);
    assert!(saved().contains("读不了"));
    upload.attachment_ids = Some(vec![302]);
    e.handle_edit(upload.clone(), true, T + 6.)?;
    assert!(!saved().contains("读不了"));
    assert_eq!(saved().matches("模拟网页的内容").count(), 1);
    upload.text = "https://example.org/c".into();
    e.handle_edit(upload, true, T + 7.)?;
    assert!(!saved().contains("模拟网页的内容"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn removing_a_document_does_not_hide_recalled_sources_from_later_withdrawal() -> Test {
    use dsbot::models::ChannelPlace;
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let http = Mock::default();
    let parser = Parser::default();
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    for (channel, name) in [(100, "大厅"), (200, "资料")] {
        e.set_place(
            channel,
            ChannelPlace {
                guild_id: 1,
                name: name.into(),
                public: true,
                ..Default::default()
            },
            "甲服",
        )?;
    }
    let reply = completion(json!([{"type":"reply","messages":["收到"]}]));
    let earlier = IncomingMessage {
        channel_id: 200,
        author_id: 33,
        ..msg(3, "通知甲乙丙")
    };
    e.handle_message(earlier, T)?;
    let r = request(e.start(200, &info(), T)?);
    drop(e.finish(r, Ok(reply.clone()), T + 1.)?);
    let mut source = IncomingMessage {
        author_id: 12,
        mentions_bot: false,
        ..msg(1, "https://example.org/start")
    };
    e.handle_message(source.clone(), T + 2.)?;
    e.handle_message(msg(2, "看看链接和通知"), T + 3.)?;
    let r = request(e.start(100, &info(), T + 3.)?);
    let lookup = completion(json!([{"type":"read","to":1},{"type":"recall","channel":"资料"}]));
    let ready = task(e.finish(r, Ok(lookup), T + 4.)?)
        .run(&svc, || T + 5.)
        .await?;
    let r = request(e.finish_tools(ready, T + 5.)?);
    drop(e.finish(r, Ok(reply), T + 6.)?);
    let tool = || db.record_turns(100).unwrap()[2].content.to_string();
    assert!(tool().contains("模拟网页的内容") && tool().contains("通知甲乙丙"));
    source.text = "https://example.org/edited".into();
    e.handle_edit(source, true, T + 7.)?;
    assert!(!tool().contains("模拟网页的内容") && tool().contains("通知甲乙丙"));
    e.handle_delete(200, &[3])?;
    assert!(!tool().contains("通知甲乙丙"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn bubble_discovers_interests_from_chat_without_exposing_private_annotations() -> Test {
    let (db, cards, mem) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
    );
    db.switch_dm(900, 11, 1)?;
    mem.dm_add(11, "只在聊天请求中附加", false, "user", T)?;
    cards.put(1, 11, "甲", "不许进入兴趣提取的角色卡", "user", T)?;
    let (mut cfg, http, parser) = (AppConfig::default(), Mock::default(), Parser::default());
    cfg.bot.timezone = "UTC".into();
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?
        .with_memory(&cards, &mem, T)?
        .with_tools(&svc)
        .with_roll(|| 0.);
    e.handle_message(msg(1, "铁路旅行"), T)?;
    let req = request(e.start(100, &info(), T)?);
    assert!(
        json!(req.payload())
            .to_string()
            .contains("只在聊天请求中附加")
    );
    drop(e.finish(
        req,
        Ok(completion(json!([{"type":"reply","messages":["好"]}]))),
        T + 1.,
    )?);
    let mut e = Engine::new(&db, &cfg, None)?
        .with_memory(&cards, &mem, T + 5.)?
        .with_tools(&svc)
        .with_roll(|| 0.);
    e.settings
        .set(Scope::Channel(100), "bubble", &json!("high"))?;
    e.register(100, 1, None, None, None)?;
    assert!(matches!(e.start(100, &info(), T + 5.)?, Step::Idle));
    let at = T + 7210.;
    let scout = request(e.start(100, &info(), at)?);
    let body = json!(scout.payload());
    assert_eq!(body["max_tokens"], 300);
    assert!(body.to_string().contains("铁路旅行"));
    assert!(!body.to_string().contains("只在聊天请求中附加"));
    assert!(!body.to_string().contains("不许进入兴趣提取的角色卡"));
    let topics = Completion {
        content: json!({"topics":["铁路 site:other.example"]}).to_string(),
        ..Default::default()
    };
    let plan = task(e.finish(scout, Ok(topics), at + 1.)?);
    let ready = plan.run(&svc, || at + 2.).await?;
    let req = request(e.finish_tools(ready, at + 3.)?);
    assert!(json!(req.payload()).to_string().contains("乘车安排"));
    let calls = http.calls.borrow();
    assert!(
        calls[0].1["query"]
            .as_str()
            .unwrap()
            .starts_with("铁路 site:x.com after:")
    );
    assert_eq!(db.record_turns(100)?.len(), 2);
    Ok(())
}

/// 大厅（100）和别的服务器的频道（200）连通，那边先聊了几句。
fn linked<'a>(e: &mut Engine<'a>) -> Test {
    for (guild, channel, name) in [(1, 100, "大厅"), (2, 200, "那边")] {
        let place = dsbot::models::ChannelPlace {
            guild_id: guild,
            name: name.into(),
            public: true,
            ..Default::default()
        };
        e.set_place(channel, place, "某服")?;
    }
    e.link_channels(100, 200, T - 900.)?;
    for (id, text) in [(1, "周六去爬山吗"), (2, "我家在南京路八号"), (3, "晚安")] {
        let at = T - 800. + id as f64 * 70.;
        let there = IncomingMessage {
            guild_id: 2,
            channel_id: 200,
            author_id: 20,
            author_name: "小红".into(),
            ..msg(id, text)
        };
        e.handle_message(there, at)?;
        let r = request(e.start(200, &info(), at)?);
        drop(e.finish(r, Ok(said("嗯")), at + 1.)?);
    }
    Ok(())
}
fn said(text: &str) -> Completion {
    completion(json!([{"type":"reply","messages":[text]}]))
}
fn search(query: &str) -> Completion {
    completion(json!([{"type":"search","query":query}]))
}
fn first_text(e: &mut Engine<'_>, step: Step<'_>) -> rusqlite::Result<Option<String>> {
    let Step::Send(mut out) = step else {
        return Ok(None);
    };
    Ok(match e.next_send(&mut out)? {
        Some(Outgoing::Text { text, .. }) => Some(text),
        _ => None,
    })
}

/// 去查资料的时候，另一边不管删掉几条不相干的消息，都不从头再查一遍、再付一次钱。
#[tokio::test(flavor = "current_thread")]
async fn unrelated_remote_deletions_never_repeat_a_search() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    linked(&mut e)?;
    e.handle_message(msg(9, "帮我查班次"), T)?;
    let r = request(e.start(100, &info(), T)?);
    e.handle_delete(200, &[1])?;
    let ready = task(e.finish(r, Ok(search("班次")), T + 1.)?)
        .run(&svc, || T + 2.)
        .await?;
    e.handle_delete(200, &[2])?;
    let r = request(e.finish_tools(ready, T + 2.)?);
    assert!(json!(r.payload()).to_string().contains("乘车安排"));
    e.handle_delete(200, &[3])?;
    let step = e.finish(r, Ok(said("末班车十点半")), T + 3.)?;
    assert_eq!(first_text(&mut e, step)?.as_deref(), Some("末班车十点半"));
    assert_eq!(db.count_usage(DAY, 1, "mention")?, 2);
    assert_eq!(db.count_usage(DAY, 1, "search")?, 1);
    Ok(())
}

/// 要搜的就是刚删掉的内容：不能拿去搜。
#[tokio::test(flavor = "current_thread")]
async fn withdrawn_text_is_not_sent_to_the_search_engine() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    linked(&mut e)?;
    e.handle_message(msg(9, "小红家怎么走"), T)?;
    let r = request(e.start(100, &info(), T)?);
    e.handle_delete(200, &[2])?;
    let step = e.finish(r, Ok(search("南京路八号 怎么走")), T + 1.)?;
    assert!(matches!(step, Step::Idle) && http.calls.borrow().is_empty());
    let again = request(e.start(100, &info(), T + 2.)?);
    assert!(!json!(again.payload()).to_string().contains("南京路"));
    Ok(())
}

/// 写答复时另一边删了消息：读过的文章要留在记录里，追问时用得上。
#[tokio::test(flavor = "current_thread")]
async fn an_article_stays_in_history_when_a_remote_message_is_deleted() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    linked(&mut e)?;
    let link = IncomingMessage {
        author_id: 12,
        author_name: "乙".into(),
        mentions_bot: false,
        ..msg(8, "https://example.org/start")
    };
    e.handle_message(link, T)?;
    e.handle_message(msg(9, "上面那篇讲了什么，和小红说的一样吗"), T)?;
    let r = request(e.start(100, &info(), T)?);
    let sid = db.load_conversation(-1, 0)?.next_short_id;
    let read = completion(json!([{"type":"read","to":sid}]));
    let ready = task(e.finish(r, Ok(read), T + 1.)?)
        .run(&svc, || T + 2.)
        .await?;
    let r = request(e.finish_tools(ready, T + 2.)?);
    e.handle_delete(200, &[2])?;
    drop(e.finish(r, Ok(said("讲坐车的")), T + 3.)?);
    e.handle_message(msg(10, "具体怎么坐"), T + 60.)?;
    let r = request(e.start(100, &info(), T + 60.)?);
    let input = json!(r.payload()).to_string();
    assert!(input.contains("模拟网页的内容") && !input.contains("南京路"));
    Ok(())
}

/// 资料查好了，回话时却出了错：记下已经查过，下一轮不能以为还没查、再花一次钱。
#[tokio::test(flavor = "current_thread")]
async fn a_finished_lookup_is_remembered_when_the_answer_fails() -> Test {
    for status in [500, 400] {
        let (cfg, parser) = (AppConfig::default(), Parser::default());
        let (db, http) = (Store::in_memory()?, Mock::default());
        let svc = Services::new(&http, &cfg, &parser, "test", None);
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
        e.handle_message(msg(9, "帮我查班次"), T)?;
        let r = request(e.start(100, &info(), T)?);
        let ready = task(e.finish(r, Ok(search("班次")), T + 1.)?)
            .run(&svc, || T + 2.)
            .await?;
        let r = request(e.finish_tools(ready, T + 2.)?);
        let failure = Failure::Rejected {
            status: Some(status),
            usage: None,
        };
        let Step::Send(mut out) = e.finish(r, Err(failure), T + 3.)? else {
            panic!("出错了没有告诉叫它的人")
        };
        let Some(Outgoing::React { message_id, emoji }) = e.next_send(&mut out)? else {
            panic!("没加记号")
        };
        assert_eq!((message_id, emoji.as_str()), (9, "⚠️"));
        e.acknowledge(&mut out, true)?;
        drop(out);
        let turns = db.record_turns(100)?;
        let kept = |part: &str| turns.iter().any(|t| t.content.to_string().contains(part));
        assert!(kept("帮我查班次") && kept("search") && kept("这次没查成"));
        assert!(matches!(e.start(100, &info(), T + 90.)?, Step::Idle));
    }
    Ok(())
}

/// 第一次请求对方收下了，之后查到的内容才被拒。前面带着的另一边聊天不能跟着抹掉。
#[tokio::test(flavor = "current_thread")]
async fn a_rejected_lookup_does_not_blank_chatter_that_was_already_accepted() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    linked(&mut e)?;
    let chat = IncomingMessage {
        guild_id: 2,
        channel_id: 200,
        author_id: 20,
        author_name: "小红".into(),
        mentions_bot: false,
        ..msg(8, "今晚停电")
    };
    e.handle_message(chat, T - 5.)?;
    e.handle_message(msg(9, "帮我查班次"), T)?;
    let r = request(e.start(100, &info(), T)?);
    assert!(json!(r.payload()).to_string().contains("今晚停电"));
    let ready = task(e.finish(r, Ok(search("班次")), T + 1.)?)
        .run(&svc, || T + 2.)
        .await?;
    let r = request(e.finish_tools(ready, T + 2.)?);
    let failure = Failure::Rejected {
        status: Some(400),
        usage: None,
    };
    drop(e.finish(r, Err(failure), T + 3.)?);
    let turns = db.record_turns(-1)?;
    assert!(
        turns
            .iter()
            .any(|t| t.content.to_string().contains("今晚停电"))
    );
    Ok(())
}

/// 聊天停下来一阵以后，看一次大家对什么感兴趣，冒泡找话题时用得上。只看一次。
#[test]
fn interests_are_noted_once_after_the_chat_goes_quiet() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    e.settings
        .set(Scope::Channel(100), "bubble", &json!("high"))?;
    for i in 1..=4 {
        let chat = IncomingMessage {
            mentions_bot: false,
            ..msg(i, "周末去看羽毛球公开赛")
        };
        e.handle_message(chat, T + i as f64)?;
    }
    use dsbot::engine::compact::Mode;
    assert!(e.maintain(100, &info(), Mode::Due, T + 300.)?.is_none());
    let look = e.maintain(100, &info(), Mode::Due, T + 700.)?.unwrap();
    assert_eq!(look.kind(), "bubble");
    assert!(json!(look.payload()).to_string().contains("羽毛球公开赛"));
    assert!(e.maintain(100, &info(), Mode::Due, T + 701.)?.is_none());
    let found = Completion {
        content: json!({"topics":["羽毛球"]}).to_string(),
        ..Default::default()
    };
    assert!(e.finish_maintenance(look, Ok(found), T + 702.)?.is_none());
    assert_eq!(db.interests(100)?[0].0, "羽毛球");
    assert!(e.maintain(100, &info(), Mode::Due, T + 1500.)?.is_none());
    Ok(())
}

/// 文章读到了，回话时却出了错。再叫它看一次时要真的再读，不能说前面已经给它看过。
#[tokio::test(flavor = "current_thread")]
async fn an_article_can_be_read_again_after_a_failed_answer() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let link = IncomingMessage {
        author_id: 12,
        author_name: "乙".into(),
        mentions_bot: false,
        ..msg(8, "https://example.org/start")
    };
    e.handle_message(link, T)?;
    let read = || completion(json!([{"type":"read","to":1}]));
    for (mid, fails) in [(9, true), (10, false)] {
        let at = T + 100. * mid as f64;
        e.handle_message(msg(mid, "上面那篇讲了什么"), at)?;
        let r = request(e.start(100, &info(), at)?);
        let ready = task(e.finish(r, Ok(read()), at + 1.)?)
            .run(&svc, || at + 2.)
            .await?;
        let r = request(e.finish_tools(ready, at + 2.)?);
        let shown = json!(r.payload())["messages"]
            .as_array()
            .and_then(|all| all.last())
            .unwrap()
            .to_string();
        assert!(shown.contains("模拟网页的内容"), "{shown}");
        let result = if fails {
            Err(Failure::Rejected {
                status: Some(500),
                usage: None,
            })
        } else {
            Ok(said("讲坐车的"))
        };
        drop(e.finish(r, result, at + 3.)?);
    }
    Ok(())
}

/// 连通之前攒着的闲聊已经被接口收下过，之后查到的内容被拒，不能连它一起抹掉。
#[tokio::test(flavor = "current_thread")]
async fn a_rejected_lookup_keeps_the_channels_own_words_from_before_linking() -> Test {
    let (cfg, parser) = (AppConfig::default(), Parser::default());
    let (db, http) = (Store::in_memory()?, Mock::default());
    let svc = Services::new(&http, &cfg, &parser, "test", None);
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let early = IncomingMessage {
        mentions_bot: false,
        ..msg(5, "今晚小区停电")
    };
    e.handle_message(early, T - 1000.)?;
    linked(&mut e)?;
    let kept = |db: &Store| -> rusqlite::Result<bool> {
        let turns = db.record_turns(100)?;
        Ok(turns
            .iter()
            .any(|t| t.content.to_string().contains("今晚小区停电")))
    };
    assert!(kept(&db)?);
    e.handle_message(msg(9, "帮我查班次"), T)?;
    let r = request(e.start(100, &info(), T)?);
    assert!(json!(r.payload()).to_string().contains("今晚小区停电"));
    let ready = task(e.finish(r, Ok(search("班次")), T + 1.)?)
        .run(&svc, || T + 2.)
        .await?;
    let r = request(e.finish_tools(ready, T + 2.)?);
    let failure = Failure::Rejected {
        status: Some(400),
        usage: None,
    };
    drop(e.finish(r, Err(failure), T + 3.)?);
    assert!(kept(&db)?);
    Ok(())
}
