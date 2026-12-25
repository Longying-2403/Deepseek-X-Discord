//! 从入口驱动到新一轮请求，断言授权收紧后连同数据库里的旧上下文一起撤回。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Request, Step},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage, Usage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
struct Fixture {
    db: Store,
    cards: CardStore,
    mem: MemoryStore,
    cfg: AppConfig,
}
impl Fixture {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cards: CardStore::in_memory()?,
            mem: MemoryStore::in_memory()?,
            cfg: AppConfig::default(),
        })
    }
    fn engine(&self) -> rusqlite::Result<Engine<'_>> {
        Engine::new(&self.db, &self.cfg, None)?.with_memory(&self.cards, &self.mem, T)
    }
    fn seed(&self) -> rusqlite::Result<()> {
        self.db.switch_dm(900, 11, 1)?;
        self.mem.dm_add(11, "蓝杯奶茶", false, "user", T)?;
        self.mem.dm_add(11, "机密橙子", true, "user", T)?;
        Ok(())
    }
    fn stored(&self, id: i64) -> rusqlite::Result<String> {
        Ok(self
            .db
            .record_turns(id)?
            .iter()
            .map(|t| t.content.to_string())
            .collect())
    }
}
fn msg(channel: u64, guild: u64, mid: u64) -> IncomingMessage {
    IncomingMessage {
        author_id: 11,
        author_name: "甲".into(),
        message_id: mid,
        channel_id: channel,
        guild_id: guild,
        text: format!("公开发言{mid}"),
        mentions_bot: true,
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
fn place(guild: u64, name: &str, public: bool) -> ChannelPlace {
    ChannelPlace {
        guild_id: guild,
        name: name.into(),
        public,
        ..Default::default()
    }
}
fn req(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(r) = step else {
        panic!("预期模型请求")
    };
    r
}
fn output(value: serde_json::Value) -> Completion {
    Completion {
        content: json!({"actions":[value]}).to_string(),
        usage: Usage {
            prompt_tokens: 150,
            miss: 150,
            output: 6,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn reply(text: &str) -> Completion {
    output(json!({"type":"reply","messages":[text]}))
}
fn speak(e: &mut Engine<'_>, cid: u64, gid: u64, mid: u64, at: f64) -> Test {
    assert!(e.handle_message(msg(cid, gid, mid), at)?);
    let r = req(e.start(cid, &info(), at)?);
    assert!(matches!(
        e.finish(r, Ok(reply("好")), at + 1.)?,
        Step::Send(_)
    ));
    Ok(())
}

fn check_withdrawn_source(recall: bool, write_memory: bool) -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.set_place(100, place(1, "记录", true), "甲服")?;
    e.set_place(200, place(2, "大厅", true), "乙服")?;
    if recall {
        e.link_guilds(1, 2, T)?;
    }
    let setting = if recall {
        "share_memory"
    } else {
        "cross_server"
    };
    for guild in [1, 2] {
        e.settings.set(Scope::Guild(guild), setting, &json!(true))?;
    }
    speak(&mut e, 100, 1, 11, T + 1.)?;
    f.db.add_channel_note(200, "本地备注要保留", T + 2.)?;
    let mut question = msg(200, 2, 22);
    question.text = "那边在聊什么".into();
    if recall {
        question.author_id = 12;
        question.author_name = "乙".into();
    }
    assert!(e.handle_message(question, T + 3.)?);
    let mut r = req(e.start(200, &info(), T + 3.)?);
    if recall {
        let lookup = output(json!({"type":"recall","channel":"「甲服」服务器的 #记录"}));
        r = req(e.finish(r, Ok(lookup), T + 4.)?);
    }
    assert!(json!(r.payload()).to_string().contains("公开发言11"));
    e.handle_delete(100, &[11])?;
    let completion = if write_memory {
        output(json!({"type":"memory","op":"add","text":"公开发言11"}))
    } else {
        output(json!({"type":"reply","messages":["随便聊聊"],"note":"公开发言11"}))
    };
    let step = e.finish(r, Ok(completion), T + 5.)?;
    if write_memory {
        assert!(matches!(step, Step::Idle));
        let kept = f
            .mem
            .entries(2)?
            .iter()
            .any(|m| m.text.contains("公开发言11"));
        assert!(!kept, "撤回原文写进了乙服长期记忆");
        assert!(f.stored(200)?.is_empty());
        let again = req(e.start(200, &info(), T + 6.)?);
        let input = json!(again.payload()).to_string();
        assert!(input.contains("那边在聊什么") && !input.contains("公开发言11"));
        assert!(matches!(
            e.finish(again, Ok(reply("他删掉了")), T + 7.)?,
            Step::Send(_)
        ));
    } else {
        assert!(matches!(step, Step::Send(_)));
        drop(step);
        // 翻记录的那一步照样留着，只清掉撤回的那句。
        let turns = f.db.record_turns(200)?;
        assert_eq!(turns.len(), if recall { 4 } else { 2 });
        let first = turns[0].content.to_string();
        assert!(first.contains("本地备注要保留") && first.contains("那边在聊什么"));
        let last = turns.last().unwrap().content.to_string();
        assert!(last.contains("随便聊聊"));
        let saved = f.stored(200)?.contains("公开发言11");
        assert!(e.handle_message(msg(200, 2, 23), T + 7.)?);
        let next = req(e.start(200, &info(), T + 7.)?);
        let reused = json!(next.payload()).to_string().contains("公开发言11");
        assert!(
            !saved && !reused,
            "撤回后，目标频道入库={saved}，下一轮模型可见={reused}"
        );
    }
    Ok(())
}

#[test]
fn verify_recent_is_not_saved_after_withdrawal() -> Test {
    check_withdrawn_source(false, false)
}

#[test]
fn verify_lookup_is_not_saved_after_withdrawal() -> Test {
    check_withdrawn_source(true, false)
}

#[test]
fn verify_withdrawal_before_memory_write() -> Test {
    check_withdrawn_source(false, true)?;
    check_withdrawn_source(true, true)
}

/// 没写完要重说的，接着问。去查刚删掉的内容，或者重说时又提到它，就拿现在的记录重新问。
#[test]
fn a_retry_or_lookup_never_brings_withdrawn_text_back() -> Test {
    for cut in [true, false] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.set_place(100, place(1, "记录", true), "甲服")?;
        e.set_place(200, place(1, "大厅", true), "甲服")?;
        e.settings
            .set(Scope::Guild(1), "share_memory", &json!(true))?;
        speak(&mut e, 100, 1, 11, T + 1.)?;
        e.handle_message(msg(200, 1, 22), T + 3.)?;
        let r = req(e.start(200, &info(), T + 3.)?);
        assert!(json!(r.payload()).to_string().contains("公开发言11"));
        e.handle_delete(100, &[11])?;
        let (r, answer) = if cut {
            let part = Completion {
                content: r#"{"actions":["#.into(),
                finish_reason: Some("length".into()),
                ..Default::default()
            };
            let retry = req(e.finish(r, Ok(part), T + 4.)?);
            (retry, reply("他说公开发言11"))
        } else {
            let lookup = json!({"type":"recall","channel":"记录","about":"公开发言11"});
            (r, output(lookup))
        };
        assert!(matches!(e.finish(r, Ok(answer), T + 4.)?, Step::Idle));
        let again = req(e.start(200, &info(), T + 5.)?);
        let input = json!(again.payload()).to_string();
        assert!(input.contains("公开发言22") && !input.contains("公开发言11"));
    }
    Ok(())
}

#[test]
fn withdraw_edit_delete_clear_redacts_history_even_after_restart() -> Test {
    for operation in 0..4 {
        let f = Fixture::new()?;
        f.seed()?;
        let mut e = f.engine()?;
        speak(&mut e, 100, 1, 1, T)?;
        let text = f.stored(100)?;
        assert!(text.contains("蓝杯奶茶") && !text.contains("机密橙子"));
        let mut e = f.engine()?;
        match operation {
            0 => assert!(e.edit_dm_memory(11, 1, Some("绿杯果茶"), None, T + 2.)?),
            1 => assert!(e.edit_dm_memory(11, 1, None, Some(true), T + 2.)?),
            2 => assert!(e.delete_dm_memory(11, 1)?),
            _ => assert_eq!(e.clear_dm_memory(11, T + 2.)?, 2),
        }
        let text = f.stored(100)?;
        assert!(text.contains("公开发言1") && !text.contains("蓝杯奶茶"));
        assert!(f.db.dm_memory_turns(Some(11), None)?.is_empty());
        e.handle_message(msg(100, 1, 2), T + 5.)?;
        let next = json!(req(e.start(100, &info(), T + 5.)?).payload()).to_string();
        assert!(!next.contains("蓝杯奶茶") && !next.contains("机密橙子"));
        assert_eq!(next.contains("绿杯果茶"), operation == 0);
    }
    Ok(())
}
#[test]
fn two_users_can_revoke_independently() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    f.db.switch_dm(901, 12, 1)?;
    f.mem.dm_add(12, "乙的偏好", false, "user", T)?;
    let mut e = f.engine()?;
    e.handle_message(
        IncomingMessage {
            author_id: 12,
            author_name: "乙".into(),
            ..msg(100, 1, 1)
        },
        T,
    )?;
    speak(&mut e, 100, 1, 2, T)?;
    e.withdraw_dm_memory(Some(11), None)?;
    let text = f.stored(100)?;
    assert!(text.contains("乙的偏好") && !text.contains("蓝杯奶茶"));
    assert_eq!(f.db.dm_memory_turns(None, None)?.len(), 1);
    Ok(())
}
#[test]
fn disabled_memory_cleans_old_attachments_before_next_request() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    speak(&mut e, 100, 1, 1, T)?;
    e.settings
        .set(Scope::Guild(1), "dm_memory", &json!(false))?;
    e.handle_message(msg(100, 1, 2), T + 2.)?;
    let r = req(e.start(100, &info(), T + 2.)?);
    assert!(!json!(r.payload()).to_string().contains("蓝杯奶茶"));
    assert!(!f.stored(100)?.contains("蓝杯奶茶"));
    Ok(())
}
#[test]
fn startup_handles_interruption_between_memory_edit_and_history_redaction() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    speak(&mut e, 100, 1, 1, T)?;
    drop(e);
    // 模拟旧进程只写完独立记忆库就退出。
    f.mem.dm_edit(11, 1, None, Some(true), "user", T + 1.)?;
    assert!(f.stored(100)?.contains("蓝杯奶茶"));
    let mut e = f.engine()?;
    assert!(!f.stored(100)?.contains("蓝杯奶茶"));
    assert!(f.db.dm_memory_turns(None, None)?.is_empty());
    e.handle_message(msg(100, 1, 2), T + 2.)?;
    assert!(
        !json!(req(e.start(100, &info(), T + 2.)?).payload())
            .to_string()
            .contains("蓝杯奶茶")
    );
    Ok(())
}

#[test]
fn mixed_lookup_and_write_cannot_smuggle_card_or_memory_into_history() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 1, 1), T)?;
    let first = req(e.start(100, &info(), T)?);
    let mixed = Completion {
        content: json!({"actions":[{"type":"who","name":"乙"},
        {"type":"card","to":1,"text":"不可信卡片"},
        {"type":"memory","op":"add","text":"无关内容"}]})
        .to_string(),
        ..Default::default()
    };
    let lookup = req(e.finish(first, Ok(mixed), T + 1.)?);
    let body = json!(lookup.payload()).to_string();
    assert!(!body.contains("不可信卡片") && !body.contains("无关内容"));
    drop(e.finish(lookup, Ok(reply("没找到")), T + 2.)?);
    assert!(!f.stored(100)?.contains("不可信卡片"));
    assert!(f.cards.get(1, 11)?.is_none() && f.mem.entries(1)?.is_empty());
    Ok(())
}

#[test]
fn unrelated_history_edit_or_delete_keeps_another_guilds_reply() -> Test {
    for edit in [false, true] {
        for typing in [false, true] {
            let f = Fixture::new()?;
            let mut e = f.engine()?;
            e.set_place(100, place(1, "记录", true), "甲服")?;
            e.set_place(200, place(2, "大厅", true), "乙服")?;
            speak(&mut e, 100, 1, 11, T)?;
            assert!(f.stored(100)?.contains("公开发言11"));
            assert!(e.handle_message(msg(200, 2, 22), T + 2.)?);
            let r = req(e.start(200, &info(), T + 2.)?);
            assert!(!json!(r.payload()).to_string().contains("公开发言11"));
            let change = |e: &mut Engine<'_>, at| -> Test {
                if edit {
                    let mut update = msg(100, 1, 11);
                    update.text = "修订后".into();
                    e.handle_edit(update, true, at)?;
                } else {
                    e.handle_delete(100, &[11])?;
                }
                assert!(!f.stored(100)?.contains("公开发言11"));
                Ok(())
            };
            if !typing {
                change(&mut e, T + 3.)?;
            }
            let Step::Send(mut out) = e.finish(r, Ok(reply("乙服回答")), T + 4.)? else {
                panic!("无关的历史变更丢弃了乙服的模型结果")
            };
            if typing {
                change(&mut e, T + 5.)?;
            }
            assert!(matches!(
                e.next_send(&mut out)?,
                Some(Outgoing::Text { text, .. }) if text == "乙服回答"
            ));
            e.acknowledge(&mut out, true)?;
            assert_eq!(f.db.record_turns(200)?.len(), 2);
        }
    }
    Ok(())
}

fn withdraw_cross_guild_source(recall: bool) -> Test {
    for (edit, quoting, typing) in [
        (false, false, false),
        (false, false, true),
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, true, true),
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.set_place(100, place(1, "记录", true), "甲服")?;
        e.set_place(200, place(2, "大厅", true), "乙服")?;
        if recall {
            e.link_guilds(1, 2, T)?;
        }
        let setting = if recall {
            "share_memory"
        } else {
            "cross_server"
        };
        for guild in [1, 2] {
            e.settings.set(Scope::Guild(guild), setting, &json!(true))?;
        }
        speak(&mut e, 100, 1, 11, T + 1.)?;
        let mut question = msg(200, 2, 22);
        question.text = "那边在聊什么".into();
        if recall {
            // 换人提问，确保甲服的文本只通过 recall 进入第二次请求。
            question.author_id = 12;
            question.author_name = "乙".into();
        }
        assert!(e.handle_message(question, T + 3.)?);
        let mut r = req(e.start(200, &info(), T + 3.)?);
        if recall {
            assert!(!json!(r.payload()).to_string().contains("公开发言11"));
            let lookup = output(json!({"type":"recall","channel":"「甲服」服务器的 #记录"}));
            r = req(e.finish(r, Ok(lookup), T + 4.)?);
        }
        assert!(json!(r.payload()).to_string().contains("公开发言11"));
        let change = |e: &mut Engine<'_>| {
            if edit {
                let mut update = msg(100, 1, 11);
                update.text = "改过的话".into();
                e.handle_edit(update, true, T + 5.)
            } else {
                e.handle_delete(100, &[11])
            }
        };
        let answer = if quoting {
            "他说了公开发言11"
        } else {
            "随便聊聊"
        };
        if !typing {
            change(&mut e)?;
        }
        let step = e.finish(r, Ok(reply(answer)), T + 5.)?;
        if quoting && !edit && !typing {
            // 要说的话刚被删掉：重新问，新的请求里没有它。
            assert!(matches!(step, Step::Idle));
            assert!(f.stored(200)?.is_empty());
            let again = req(e.start(200, &info(), T + 6.)?);
            assert!(!json!(again.payload()).to_string().contains("公开发言11"));
            continue;
        }
        let Step::Send(mut out) = step else {
            panic!("回复不见了")
        };
        if typing {
            change(&mut e)?;
        }
        let first = e.next_send(&mut out)?;
        if quoting && !edit {
            assert!(
                matches!(first, Some(Outgoing::React { message_id: 22, emoji }) if emoji == "⚠️")
            );
        } else {
            assert!(matches!(first, Some(Outgoing::Text { text, .. }) if text == answer));
        }
    }
    Ok(())
}

#[test]
fn a_recalled_message_deleted_meanwhile_is_not_repeated() -> Test {
    withdraw_cross_guild_source(true)
}

#[test]
fn a_recent_interaction_deleted_meanwhile_is_not_repeated() -> Test {
    withdraw_cross_guild_source(false)
}

#[test]
fn explicit_server_limits_same_named_channel_and_revocation_aborts_lookup() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.link_guilds(1, 2, T)?;
    for (cid, g, name, server) in [
        (100, 1, "大厅", "甲服"),
        (101, 1, "记录", "甲服"),
        (200, 2, "记录", "乙服"),
    ] {
        e.settings
            .set(Scope::Channel(cid), "share_memory", &json!(true))?;
        e.set_place(cid, place(g, name, true), server)?;
    }
    speak(&mut e, 101, 1, 11, T + 1.)?;
    speak(&mut e, 200, 2, 22, T + 3.)?;
    e.handle_message(msg(100, 1, 33), T + 5.)?;
    let first = req(e.start(100, &info(), T + 5.)?);
    let lookup = req(e.finish(
        first,
        Ok(output(
            json!({"type":"recall","channel":"「乙服」服务器的 #记录"}),
        )),
        T + 6.,
    )?);
    let body = json!(lookup.payload());
    let result = body["messages"][3]["content"].as_str().unwrap();
    assert!(result.contains("公开发言22") && !result.contains("公开发言11"));
    e.settings.unset(Scope::Channel(200), "share_memory")?;
    e.set_place(200, place(2, "记录", false), "乙服")?;
    e.handle_message(msg(100, 1, 34), T + 7.)?;
    assert!(matches!(
        e.finish(lookup, Ok(reply("不该送出")), T + 8.)?,
        Step::Idle
    ));
    assert!(f.stored(100)?.is_empty());
    let next = req(e.start(100, &info(), T + 8.)?);
    let body = json!(next.payload()).to_string();
    assert!(body.contains("公开发言34") && !body.contains("公开发言22"));
    Ok(())
}

#[test]
fn rollback_on_attachment_index_failure_leaves_no_private_text() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    f.db.connection().execute_batch("CREATE TRIGGER fail_attach BEFORE INSERT ON dm_memory_attached BEGIN SELECT RAISE(ABORT, 'test'); END;")?;
    e.handle_message(msg(100, 1, 1), T)?;
    let r = req(e.start(100, &info(), T)?);
    assert!(e.finish(r, Ok(reply("错误")), T + 1.).is_err());
    assert!(f.db.record_turns(100)?.is_empty());
    assert!(f.db.load_msgmap(100)?.is_empty());
    assert!(f.db.dm_memory_turns(None, None)?.is_empty());
    Ok(())
}
#[test]
fn revoke_during_model_request_and_typing() -> Test {
    for typing in [true, false] {
        let f = Fixture::new()?;
        f.seed()?;
        let mut e = f.engine()?;
        e.handle_message(msg(100, 1, 1), T)?;
        let r = req(e.start(100, &info(), T)?);
        assert!(json!(r.payload()).to_string().contains("蓝杯奶茶"));
        if typing {
            let Step::Send(mut out) = e.finish(r, Ok(reply("你上次说想喝蓝杯奶茶")), T + 1.)?
            else {
                panic!()
            };
            e.edit_dm_memory(11, 1, None, Some(true), T + 2.)?;
            // 只有这一段，不能发了，也要让叫它的人知道。
            let mark = e.next_send(&mut out)?;
            assert!(
                matches!(mark, Some(Outgoing::React { message_id: 1, emoji }) if emoji == "⚠️")
            );
            e.acknowledge(&mut out, true)?;
            assert!(e.next_send(&mut out)?.is_none());
        } else {
            e.edit_dm_memory(11, 1, None, Some(true), T + 1.)?;
            assert!(matches!(
                e.finish(r, Ok(reply("老回答")), T + 2.)?,
                Step::Idle
            ));
            // 不能悄悄丢掉：点名还在，照撤回以后的内容重新问一次。
            let again = req(e.start(100, &info(), T + 3.)?);
            assert!(!json!(again.payload()).to_string().contains("蓝杯奶茶"));
        }
        assert!(!f.stored(100)?.contains("蓝杯奶茶"));
        assert_eq!(f.db.day_stats("2026-10-07", None, None)?.calls, 1);
    }
    Ok(())
}
#[test]
fn leaving_guild_removes_only_disallowed_attachments() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    e.link_guilds(1, 2, T)?;
    speak(&mut e, 100, 1, 1, T + 1.)?;
    speak(&mut e, 200, 2, 2, T + 3.)?;
    assert!(f.stored(200)?.contains("蓝杯奶茶"));
    e.handle_message(msg(200, 2, 3), T + 5.)?;
    let r = req(e.start(200, &info(), T + 5.)?);
    e.unlink_guild(2, T + 6.)?;
    assert!(matches!(
        e.finish(r, Ok(reply("禁止")), T + 7.)?,
        Step::Idle
    ));
    assert!(f.stored(100)?.contains("蓝杯奶茶"));
    assert!(!f.stored(200)?.contains("蓝杯奶茶"));
    assert!(f.db.leaving()?.is_empty());
    Ok(())
}
#[test]
fn failed_unlink_retries_redaction_on_restart() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    e.link_guilds(1, 2, T)?;
    speak(&mut e, 200, 2, 1, T + 1.)?;
    f.db.connection().execute_batch(
        "CREATE TRIGGER fail_update BEFORE UPDATE ON turns BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(e.unlink_guild(2, T + 3.).is_err());
    assert!(!f.db.leaving()?.is_empty());
    assert!(e.start(200, &info(), T + 4.).is_err());
    f.db.connection()
        .execute_batch("DROP TRIGGER fail_update;")?;
    let _engine = f.engine()?;
    assert!(f.db.leaving()?.is_empty());
    assert!(!f.stored(200)?.contains("蓝杯奶茶"));
    Ok(())
}
#[test]
fn shared_history_serializes_siblings_and_prevents_foreign_references() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    e.set_place(100, place(1, "大厅", true), "甲服")?;
    e.set_place(200, place(2, "小厅", true), "乙服")?;
    let key = e.link_channels(100, 200, T)?;
    e.handle_message(msg(100, 1, 1), T)?;
    let r = req(e.start(100, &info(), T)?);
    assert!(!json!(r.payload()).to_string().contains("蓝杯奶茶"));
    e.handle_message(msg(200, 2, 2), T + 1.)?;
    assert!(matches!(e.start(200, &info(), T + 1.)?, Step::Idle));
    drop(e.finish(r, Ok(reply("甲服回答")), T + 2.)?);
    let other = req(e.start(200, &info(), T + 3.)?);
    assert!(json!(other.payload()).to_string().contains("甲服回答"));
    let Step::Send(mut out) = e.finish(
        other,
        Ok(output(
            json!({"type":"reply","to":1,"messages":["乙服回答"]}),
        )),
        T + 4.,
    )?
    else {
        panic!()
    };
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text {
            reply_to: None,
            ping: false,
            ..
        })
    ));
    e.acknowledge(&mut out, true)?;
    assert_eq!(f.db.record_turns(key)?.len(), 4);
    e.handle_delete(100, &[1])?;
    assert!(!f.stored(key)?.contains("公开发言1"));
    Ok(())
}
#[test]
fn recall_limits_private_rooms_and_preserves_the_two_turn_exchange() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    e.set_place(100, place(1, "大厅", true), "甲服")?;
    e.set_place(200, place(1, "档案", true), "甲服")?;
    e.set_place(300, place(1, "隐私", false), "甲服")?;
    speak(&mut e, 200, 1, 7, T)?;
    speak(&mut e, 300, 1, 8, T + 2.)?;
    assert_eq!(e.shared_sources(1, 100)?, [200]);
    e.handle_message(msg(100, 1, 9), T + 4.)?;
    let r = req(e.start(100, &info(), T + 4.)?);
    let recall = output(json!({"type":"recall","channel":"档案"}));
    let next = req(e.finish(r, Ok(recall), T + 5.)?);
    let body = json!(next.payload());
    let tool = body["messages"][3]["content"].as_str().unwrap();
    assert!(tool.contains("公开发言7") && !tool.contains("公开发言8"));
    drop(e.finish(next, Ok(reply("找到了")), T + 6.)?);
    assert_eq!(f.db.record_turns(100)?.len(), 4);
    assert!(!f.stored(100)?.contains("公开发言8"));
    Ok(())
}
#[test]
fn changing_looked_up_card_still_answers() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    f.cards.put(1, 45, "小鱼", "旧卡", "user", T)?;
    e.handle_message(msg(100, 1, 1), T)?;
    let first = req(e.start(100, &info(), T)?);
    let tool = req(e.finish(
        first,
        Ok(output(json!({"type":"who","name":"小鱼"}))),
        T + 1.,
    )?);
    assert!(json!(tool.payload()).to_string().contains("旧卡"));
    f.cards.put(1, 45, "小鱼", "新卡", "user", T + 2.)?;
    let Step::Send(mut out) = e.finish(tool, Ok(reply("查到了")), T + 3.)? else {
        panic!("别人改了自己的卡，不该丢掉这次回答")
    };
    assert!(e.next_send(&mut out)?.is_some());
    assert_eq!(f.db.day_stats("2026-10-07", None, None)?.calls, 2);
    Ok(())
}

#[test]
fn revoking_shared_note_during_typing_drops_only_what_reveals_it() -> Test {
    let mut f = Fixture::new()?;
    f.cfg.engine.dm_shared_prompt_chars = 2000;
    f.seed()?;
    let mut e = f.engine()?;
    assert!(e.share_dm_memory(11, 1, Some("甲"))?);
    e.handle_message(
        IncomingMessage {
            author_id: 12,
            author_name: "乙".into(),
            ..msg(100, 1, 1)
        },
        T,
    )?;
    let r = req(e.start(100, &info(), T)?);
    assert!(
        json!(r.payload())["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("蓝杯奶茶")
    );
    let answer = Completion {
        content: json!({"actions":[{"type":"reply","messages":["甲爱喝蓝杯奶茶","明天见"]}]})
            .to_string(),
        ..reply("")
    };
    let Step::Send(mut out) = e.finish(r, Ok(answer), T + 1.)? else {
        panic!()
    };
    assert!(f.db.dm_memory_turns(Some(11), None)?.is_empty());
    assert!(e.share_dm_memory(11, 1, None)?);
    assert!(
        matches!(e.next_send(&mut out)?, Some(Outgoing::Text { text, .. }) if text == "明天见")
    );
    e.acknowledge(&mut out, true)?;
    assert!(e.next_send(&mut out)?.is_none());
    Ok(())
}

#[test]
fn who_lookup_retries_once_and_never_stores_recited_reply() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let secret = "独自在古老的橙色钟楼顶端偷偷收集雪花和晾晒干燥的玫瑰花瓣";
    f.cards.put(1, 45, "小鱼", secret, "user", T)?;
    e.handle_message(msg(100, 1, 1), T)?;
    let r = req(e.start(100, &info(), T)?);
    let tool = req(e.finish(r, Ok(output(json!({"type":"who","name":"小鱼"}))), T + 1.)?);
    assert!(json!(tool.payload()).to_string().contains(secret));
    let rewrite = req(e.finish(tool, Ok(reply(secret)), T + 2.)?);
    let Step::Send(mut out) = e.finish(rewrite, Ok(reply(secret)), T + 3.)? else {
        panic!()
    };
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::React { message_id: 1, .. })
    ));
    let turns = f.db.record_turns(100)?;
    assert_eq!(turns.len(), 4);
    assert!(!turns[3].content.to_string().contains(secret));
    Ok(())
}

#[test]
fn audit_history_withdrawal() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    speak(&mut e, 100, 1, 1, T)?;
    e.handle_message(msg(100, 1, 2), T + 90.)?;
    let r = req(e.start(100, &info(), T + 90.)?);
    assert!(json!(r.payload()).to_string().contains("蓝杯奶茶"));
    let Step::Send(mut out) = e.finish(r, Ok(reply("你上次说想喝蓝杯奶茶")), T + 91.)?
    else {
        panic!()
    };
    assert!(e.edit_dm_memory(11, 1, None, Some(true), T + 92.)?);
    let msg = e.next_send(&mut out)?;
    assert!(
        !matches!(msg, Some(Outgoing::Text{text,..}) if text.contains("蓝杯奶茶")),
        "撤回后仍可投递包含原文的消息"
    );
    assert!(!f.stored(100)?.contains("蓝杯奶茶"));
    Ok(())
}

#[test]
fn audit_disable_dm_memory() -> Test {
    let f = Fixture::new()?;
    f.seed()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 1, 1), T)?;
    let r = req(e.start(100, &info(), T)?);
    assert!(json!(r.payload()).to_string().contains("蓝杯奶茶"));
    let Step::Send(mut out) = e.finish(r, Ok(reply("你上次说想喝蓝杯奶茶")), T + 1.)?
    else {
        panic!()
    };
    e.settings
        .set(Scope::Guild(1), "dm_memory", &json!(false))?;
    e.refresh_privacy(T + 2.)?;
    assert!(
        !matches!(e.next_send(&mut out)?, Some(Outgoing::Text{text,..}) if text.contains("蓝杯奶茶")),
        "关闭私信记忆后仍可投递包含原文的消息"
    );
    assert!(!f.stored(100)?.contains("蓝杯奶茶"));
    Ok(())
}

#[test]
fn withdrawn_history_uses_the_actual_old_text_not_the_latest_selection() -> Test {
    let mut f = Fixture::new()?;
    f.cfg.engine.dm_memory_attach_entries = 1;
    f.seed()?;
    let mut e = f.engine()?;
    speak(&mut e, 100, 1, 1, T)?;
    f.mem.dm_add(11, "黄杯红茶", false, "user", T + 5.)?;
    e.handle_message(msg(100, 1, 2), T + 90.)?;
    let r = req(e.start(100, &info(), T + 90.)?);
    let body = json!(r.payload()).to_string();
    assert!(body.contains("蓝杯奶茶") && body.contains("黄杯红茶"));
    let answer = output(json!({"type":"reply","messages":["明天见","蓝杯奶茶"]}));
    let Step::Send(mut out) = e.finish(r, Ok(answer), T + 91.)? else {
        panic!()
    };
    e.delete_dm_memory(11, 1)?;
    assert!(matches!(e.next_send(&mut out)?, Some(Outgoing::Text{text,..}) if text == "明天见"));
    assert!(!f.stored(100)?.contains("蓝杯奶茶"));
    e.acknowledge(&mut out, true)?;
    assert!(e.next_send(&mut out)?.is_none());
    Ok(())
}

#[test]
fn edited_request_cannot_write_its_old_card_or_memory() -> Test {
    for old in [
        json!({"type":"card","to":1,"text":"旧人设"}),
        json!({"type":"memory","op":"add","text":"旧偏好"}),
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(100, 1, 1), T)?;
        let r = req(e.start(100, &info(), T)?);
        let mut update = msg(100, 1, 1);
        update.text = "别记了".into();
        e.handle_edit(update, true, T + 1.)?;
        let answer = Completion {
            content: json!({"actions":[old, {"type":"reply","messages":["记好了"]}]}).to_string(),
            ..Default::default()
        };
        // 没记，也不能说记好了：照改过的重新问。
        assert!(matches!(e.finish(r, Ok(answer), T + 2.)?, Step::Idle));
        let again = req(e.start(100, &info(), T + 2.)?);
        assert!(json!(again.payload()).to_string().contains("别记了"));
        let Step::Send(mut out) = e.finish(again, Ok(reply("好，不记")), T + 3.)? else {
            panic!()
        };
        assert!(
            matches!(e.next_send(&mut out)?, Some(Outgoing::Text{text,..}) if text == "好，不记")
        );
        assert!(f.cards.get(1, 11)?.is_none() && f.mem.entries(1)?.is_empty());
        let history = f.stored(100)?;
        assert!(!history.contains("旧人设") && !history.contains("旧偏好"));
        assert!(!history.contains("记好了"));
    }
    Ok(())
}

fn check_late_withdrawal(recall: bool) -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.set_place(100, place(1, "记录", true), "甲服")?;
    e.set_place(200, place(2, "大厅", true), "乙服")?;
    if recall {
        e.link_guilds(1, 2, T)?;
    }
    let setting = if recall {
        "share_memory"
    } else {
        "cross_server"
    };
    for guild in [1, 2] {
        e.settings.set(Scope::Guild(guild), setting, &json!(true))?;
    }
    speak(&mut e, 100, 1, 11, T + 1.)?;
    f.db.add_channel_note(200, "本地备注要保留", T + 2.)?;
    let mut question = msg(200, 2, 22);
    question.text = "那边在聊什么".into();
    if recall {
        question.author_id = 12;
        question.author_name = "乙".into();
    }
    assert!(e.handle_message(question, T + 3.)?);
    let mut r = req(e.start(200, &info(), T + 3.)?);
    if recall {
        let lookup = output(json!({"type":"recall","channel":"「甲服」服务器的 #记录"}));
        r = req(e.finish(r, Ok(lookup), T + 4.)?);
    }
    assert!(json!(r.payload()).to_string().contains("公开发言11"));
    let Step::Send(mut out) = e.finish(r, Ok(reply("他说公开发言11")), T + 5.)? else {
        panic!("未生成待发回复");
    };
    e.handle_delete(100, &[11])?;
    let next = e.next_send(&mut out)?;
    assert!(matches!(next, Some(Outgoing::React { .. })));
    e.acknowledge(&mut out, true)?;
    drop(out);
    let history = f.stored(200)?;
    assert!(history.contains("本地备注要保留") && history.contains("那边在聊什么"));
    let persisted = history.contains("公开发言11");
    drop(e);
    let mut e = f.engine()?;
    e.set_place(200, place(2, "大厅", true), "乙服")?;
    e.handle_message(msg(200, 2, 23), T + 8.)?;
    let next = req(e.start(200, &info(), T + 8.)?);
    let reused = json!(next.payload()).to_string().contains("公开发言11");
    assert!(
        !persisted && !reused,
        "原文入库={persisted}，重建引擎后仍提供给下一轮={reused}"
    );
    Ok(())
}

#[test]
fn check_b404_recent_withdrawal_after_commit() -> Test {
    check_late_withdrawal(false)
}

#[test]
fn check_b404_recall_withdrawal_after_commit() -> Test {
    check_late_withdrawal(true)
}

#[test]
fn withdrawal_preserves_identical_local_continuation() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.set_place(100, place(1, "记录", true), "甲服")?;
    e.set_place(200, place(1, "大厅", true), "甲服")?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    speak(&mut e, 100, 1, 11, T)?;
    f.db.add_channel_note(200, "本地第一行\n本地第二行", T + 1.)?;
    let mut question = msg(200, 1, 22);
    question.text = "在这边也说一次\n甲：公开发言11\n结束".into();
    e.handle_message(question, T + 2.)?;
    let r = req(e.start(200, &info(), T + 2.)?);
    drop(e.finish(r, Ok(reply("收到")), T + 3.)?);
    assert_eq!(f.stored(200)?.matches("甲：公开发言11").count(), 2);
    e.handle_delete(100, &[11])?;
    let history = f.stored(200)?;
    assert_eq!(history.matches("甲：公开发言11").count(), 1);
    assert!(history.contains("你：好"));
    assert!(history.contains("在这边也说一次\\n  甲：公开发言11\\n  结束"));
    Ok(())
}

#[test]
fn later_requests_watch_saved_excerpts_and_reset_drops_their_sources() -> Test {
    for reset in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.set_place(100, place(1, "记录", true), "甲服")?;
        e.set_place(200, place(2, "大厅", true), "乙服")?;
        for guild in [1, 2] {
            e.settings
                .set(Scope::Guild(guild), "cross_server", &json!(true))?;
        }
        speak(&mut e, 100, 1, 11, T)?;
        speak(&mut e, 200, 2, 22, T + 2.)?;
        drop(e);
        let tracked = || {
            f.db.connection().query_row(
                "SELECT count(*) FROM turn_sources WHERE source_channel=100 AND source_message=11",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        assert!(tracked()? > 0);
        if reset {
            f.db.reset_conversation(200)?;
        } else {
            let mut e = f.engine()?;
            e.set_place(200, place(2, "大厅", true), "乙服")?;
            let mut q = msg(200, 2, 23);
            q.text = "刚才他说什么".into();
            e.handle_message(q, T + 5.)?;
            let r = req(e.start(200, &info(), T + 5.)?);
            assert!(json!(r.payload()).to_string().contains("公开发言11"));
            e.handle_delete(100, &[11])?;
            assert!(matches!(
                e.finish(r, Ok(reply("公开发言11")), T + 6.)?,
                Step::Idle
            ));
            assert!(!f.stored(200)?.contains("公开发言11"));
        }
        assert_eq!(tracked()?, 0);
    }
    Ok(())
}

#[test]
fn withdrawal_after_restart_also_removes_repeated_recall_topic() -> Test {
    for found in [true, false] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.set_place(100, place(1, "记录", true), "甲服")?;
        e.set_place(200, place(1, "大厅", true), "甲服")?;
        e.settings
            .set(Scope::Guild(1), "share_memory", &json!(true))?;
        speak(&mut e, 100, 1, 11, T)?;
        e.handle_message(msg(200, 1, 22), T + 2.)?;
        let r = req(e.start(200, &info(), T + 2.)?);
        let topic = if found {
            "公开发言11"
        } else {
            "公开发言11加一个词"
        };
        let lookup = output(json!({"type":"recall","channel":"记录","about":topic}));
        let r = req(e.finish(r, Ok(lookup), T + 3.)?);
        assert!(json!(r.payload()).to_string().contains("找的是"));
        let safe = output(json!({"type":"reply","messages":["找过了"],"note":"公开发言11"}));
        drop(e.finish(r, Ok(safe), T + 4.)?);
        drop(e);
        assert!(f.stored(200)?.contains(topic));
        let mut e = f.engine()?;
        e.handle_delete(100, &[11])?;
        let history = f.stored(200)?;
        assert!(!history.contains("公开发言11"), "{history}");
        assert!(history.contains("找过了") && history.contains("公开发言22"));
    }
    Ok(())
}

/// 照念了人设卡、正在让它重说，这时要办的事用到的那句删了，重说又没成：那件事不办。
#[test]
fn a_failed_rewrite_drops_an_order_built_on_withdrawn_text() -> Test {
    for deleted in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        let secret = "独自在古老的橙色钟楼顶端偷偷收集雪花和晾晒干燥的玫瑰花瓣";
        f.cards.put(1, 11, "甲", secret, "user", T)?;
        for (channel, name) in [(100, "记录"), (200, "大厅")] {
            e.set_place(channel, place(1, name, true), "甲服")?;
        }
        e.settings
            .set(Scope::Guild(1), "share_memory", &json!(true))?;
        speak(&mut e, 100, 1, 11, T)?;
        e.handle_message(msg(200, 1, 22), T + 2.)?;
        let r = req(e.start(200, &info(), T + 2.)?);
        let input = json!(r.payload()).to_string();
        assert!(input.contains("公开发言11") && input.contains(secret));
        let mut both = reply(secret);
        both.content = json!({"actions":[{"type":"reply","messages":[secret]},
            {"type":"remind","text":"公开发言11","minutes":10}]})
        .to_string();
        let rewrite = req(e.finish(r, Ok(both), T + 3.)?);
        if deleted {
            e.handle_delete(100, &[11])?;
        }
        let failed = Err(dsbot::engine::Failure::Timeout);
        assert!(matches!(
            e.finish(rewrite, failed, T + 4.)?,
            Step::Send(_)
        ));
        assert_eq!(f.db.reminder(1)?.is_none(), deleted);
    }
    Ok(())
}
