use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outgoing, Request, Step, proactive::Mode},
    models::{ChannelInfo, Completion, IncomingMessage, Usage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";
fn message(id: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        author_id: 11,
        author_name: "甲".into(),
        channel_id: 100,
        guild_id: 1,
        text: text.into(),
        mentions_bot: true,
        ..Default::default()
    }
}
fn dm(id: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        private: true,
        mentions_bot: false,
        ..message(id, text)
    }
}
fn info() -> ChannelInfo {
    ChannelInfo {
        guild_name: "甲服".into(),
        channel_name: "闲聊".into(),
        bot_name: "小D".into(),
        ..Default::default()
    }
}
fn personal() -> ChannelInfo {
    ChannelInfo {
        dm_user: Some(11),
        dm_with: Some("甲".into()),
        ..info()
    }
}
fn reply(text: &str) -> Completion {
    Completion {
        content: json!({"actions":[{"type":"reply","messages":[text]}]}).to_string(),
        usage: Usage {
            prompt_tokens: 100,
            miss: 100,
            output: 12,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn request(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(req) = step else {
        panic!("没有预期的请求")
    };
    req
}

#[test]
fn private_waits_for_typing_then_rechecks_quote_when_another_message_arrives() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(dm(10, "看看这个"), T)?;
    e.handle_typing(100, T + 2.);
    assert!(matches!(e.start(100,&personal(),T+3.)?,Step::WaitUntil(t) if t==T+8.));
    e.handle_typing(100, T + 14.);
    let req = request(e.start(100, &personal(), T + 15.)?);
    assert!(matches!(e.start(100, &personal(), T + 15.)?, Step::Idle));
    let Step::Send(mut out) = e.finish(req, Ok(reply("收到")), T + 18.)? else {
        panic!()
    };
    assert_eq!(out.delay(), Some(0.5));
    e.handle_message(dm(11, "还有一个"), T + 18.2)?;
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text {
            reply_to: Some(10),
            ping: true,
            ..
        })
    ));
    e.acknowledge(&mut out, true)?;
    let next = request(e.start(100, &personal(), T + 22.)?);
    let input = json!(next.payload());
    assert_eq!(input["messages"].as_array().unwrap().len(), 4);
    assert!(
        input["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("还有一个")
    );
    Ok(())
}

#[test]
fn switch_before_response_or_during_typing_never_forwards_old_dm() -> Test {
    for during_typing in [true, false] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = Engine::new(&db, &cfg, None)?;
        db.set_dm_prompt(11, 1, "机密甲")?;
        db.set_dm_prompt(11, 2, "偏好乙")?;
        e.handle_message(dm(1, "原话"), T)?;
        let req = request(e.start(100, &personal(), T + 3.)?);
        db.add_channel_note(100, "甲服旧备注", T + 3.)?;
        if during_typing {
            let Step::Send(mut out) = e.finish(req, Ok(reply("旧服生成")), T + 4.)? else {
                panic!()
            };
            e.move_dm(100, 11, 2)?;
            assert!(e.next_send(&mut out)?.is_none());
            e.handle_message(
                IncomingMessage {
                    guild_id: 2,
                    ..dm(2, "新话")
                },
                T + 6.,
            )?;
        } else {
            e.move_dm(100, 11, 2)?;
            assert!(matches!(
                e.finish(req, Ok(reply("旧服生成")), T + 4.)?,
                Step::Idle
            ));
            assert_eq!(db.day_stats(DAY, None, None)?.outcomes["discarded"], 1);
        }
        assert!(!e.handle_message(dm(3, "迟到的旧服消息"), T + 7.)?);
        assert_eq!(db.dm_home(11)?, Some((2, Some(100))));
        assert!(db.channel_notes(100)?.is_empty());
        let next = request(e.start(100, &personal(), T + 10.)?);
        let payload = json!(next.payload());
        assert_eq!(payload["user_id"], "guild-2");
        let s = payload.to_string();
        assert!(!s.contains("甲服旧备注") && !s.contains("迟到的旧服消息"));
        assert!(s.contains("偏好乙") && !s.contains("机密甲") && !s.contains("旧服生成"));
        assert_eq!(payload["messages"].as_array().unwrap().len(), 2);
        assert!(db.record_turns(100)?.is_empty());
        assert_eq!(db.day_stats(DAY, None, None)?.calls, 1);
    }
    Ok(())
}

#[test]
fn edit_keeps_the_answer_while_deleting_the_question_or_reset_discards_it() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    // 等模型时改了错字：照常回答，记录里换成改过的样子，不再付第二次钱。
    e.handle_message(message(1, "改之前"), T)?;
    let first = request(e.start(100, &info(), T)?);
    e.handle_edit(message(1, "改之后"), true, T + 1.)?;
    assert!(matches!(e.start(100, &info(), T + 1.)?, Step::Idle));
    let Step::Send(mut out) = e.finish(first, Ok(reply("答案")), T + 2.)? else {
        panic!("编辑丢掉了回复")
    };
    assert!(e.next_send(&mut out)?.is_some());
    e.acknowledge(&mut out, true)?;
    let stored = db.record_turns(100)?[0].content.to_string();
    assert!(stored.contains("改之后") && stored.contains("已编辑") && !stored.contains("改之前"));
    assert!(e.pending(100).is_empty());
    e.reset_channel(100)?;

    // 叫它的消息删掉了，或者记录清空了：不回，也不写进记录。
    e.handle_message(message(3, "删掉的问题"), T + 40.)?;
    let second = request(e.start(100, &info(), T + 40.)?);
    e.handle_delete(100, &[3])?;
    assert!(matches!(
        e.finish(second, Ok(reply("不应发出")), T + 43.)?,
        Step::Idle
    ));
    assert!(e.pending(100).is_empty());
    e.handle_message(message(2, "清空前"), T + 44.)?;
    let third = request(e.start(100, &info(), T + 44.)?);
    e.reset_channel(100)?;
    assert!(matches!(
        e.finish(third, Ok(reply("不应写回")), T + 45.)?,
        Step::Idle
    ));
    assert!(db.record_turns(100)?.is_empty());
    assert_eq!(db.day_stats(DAY, None, None)?.outcomes["discarded"], 2);
    Ok(())
}

#[test]
fn edits_and_deletions_reach_the_next_request_after_restart() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(message(1, "旧标题"), T)?;
    e.handle_message(message(2, "要删除的正文"), T)?;
    let req = request(e.start(100, &info(), T)?);
    drop(e.finish(req, Ok(reply("已收到")), T + 1.)?);
    drop(e);
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_edit(message(1, "新标题"), true, T + 2.)?;
    e.handle_delete(100, &[2])?;
    e.handle_message(message(3, "刚才说了什么"), T + 3.)?;
    let req = request(e.start(100, &info(), T + 3.)?);
    let history = json!(req.payload())["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(history.contains("新标题") && history.contains("已编辑") && history.contains("已删除"));
    assert!(!history.contains("要删除的正文") && !history.contains("旧标题"));
    Ok(())
}

#[test]
fn disabled_areas_and_changed_permissions_cannot_trigger_or_receive() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.settings
        .set(Scope::Category(9), "enabled", &json!(false))?;
    let msg = IncomingMessage {
        category_id: Some(9),
        parent_id: Some(8),
        ..message(1, "私密")
    };
    assert!(!e.handle_message(msg.clone(), T)?);
    assert!(e.pending(100).is_empty());
    e.settings.set(Scope::Channel(8), "enabled", &json!(true))?;
    assert!(e.handle_message(msg.clone(), T)?);
    assert!(!e.handle_message(msg, T)?);
    let req = request(e.start(100, &info(), T)?);
    e.settings
        .set(Scope::Channel(100), "enabled", &json!(false))?;
    assert!(matches!(
        e.finish(req, Ok(reply("别发")), T + 1.)?,
        Step::Idle
    ));
    assert!(matches!(e.start(100, &info(), T + 1.)?, Step::Idle));
    assert!(e.pending(100).is_empty());
    assert!(db.record_turns(100)?.is_empty());
    Ok(())
}

#[test]
fn no_new_human_message_means_no_ordinary_proactive_call() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?.with_roll(|| 0.);
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    e.register(100, 1, None, None, None)?;
    assert!(matches!(e.start(100, &info(), T)?, Step::Idle));
    e.handle_message(
        IncomingMessage {
            is_bot: true,
            ..message(1, "机器人")
        },
        T,
    )?;
    assert!(matches!(e.start(100, &info(), T + 31.)?, Step::Idle));
    e.handle_message(
        IncomingMessage {
            mentions_bot: false,
            ..message(2, "闲聊")
        },
        T + 40.,
    )?;
    e.handle_typing(100, T + 60.);
    assert!(matches!(e.start(100, &info(), T + 70.)?, Step::Idle));
    let req = request(e.start(100, &info(), T + 90.)?);
    assert_eq!(req.mode(), Mode::Proactive);
    let Step::Send(mut out) = e.finish(req, Ok(reply("接一句")), T + 91.)? else {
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
    for minutes in 1..=120 {
        assert!(matches!(
            e.start(100, &info(), T + 90. + 60. * minutes as f64)?,
            Step::Idle
        ));
    }
    assert_eq!(db.count_usage(DAY, 1, "proactive")?, 1);
    Ok(())
}

#[test]
fn budget_rejection_never_contacts_model_and_dm_warning_is_daily() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.settings
        .set(Scope::Guild(1), "dm_daily_budget_usd", &json!(0.))?;
    for i in 1..=2 {
        let now = T + i as f64 * 60.;
        e.handle_message(dm(i, "继续"), now)?;
        let Step::Send(mut out) = e.start(100, &personal(), now + 4.)? else {
            panic!()
        };
        let sent = e.next_send(&mut out)?.unwrap();
        if i == 1 {
            assert!(matches!(sent, Outgoing::Text { reply_to: None, .. }));
        } else {
            assert!(matches!(sent, Outgoing::React { message_id: 2, .. }));
        }
        e.acknowledge(&mut out, true)?;
    }
    assert_eq!(db.day_stats(DAY, None, None)?.calls, 0);
    Ok(())
}

#[test]
fn timeout_does_not_swallow_new_mention_or_charge_twice() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(message(1, "第一条"), T)?;
    let req = request(e.start(100, &info(), T)?);
    e.handle_message(message(2, "第二条"), T + 1.)?;
    let Step::Send(mut out) = e.finish(req, Err(Failure::Timeout), T + 2.)? else {
        panic!()
    };
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::React { message_id: 1, .. })
    ));
    e.acknowledge(&mut out, true)?;
    let req = request(e.start(100, &info(), T + 3.)?);
    let payload = json!(req.payload());
    let user = payload["messages"][1]["content"].as_str().unwrap();
    assert!(user.contains("第一条") && user.contains("第二条"));
    assert!(matches!(
        e.finish(req, Err(Failure::Cancelled(None)), T + 4.)?,
        Step::Idle
    ));
    let stats = db.day_stats(DAY, None, None)?;
    assert_eq!((stats.calls, stats.outcomes["error"]), (1, 1));
    assert!(stats.cost > 0.);
    // 还没发出去就作废的不算问过，点名留着重新问。
    assert!(matches!(e.start(100, &info(), T + 5.)?, Step::Request(_)));
    Ok(())
}

#[test]
fn moving_dm_invalidates_other_channels_using_revoked_memory() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let (cards, mem) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
    mem.dm_add(11, "只许在甲服使用", false, "user", T)?;
    let mut e = Engine::new(&db, &cfg, None)?.with_memory(&cards, &mem, T)?;
    e.move_dm(200, 11, 1)?;
    let mut conv = db.load_conversation(100, 1)?;
    let memory = dsbot::render::render_dm_memory("甲", &["只许在甲服使用".into()]).join("\n");
    db.append_round(
        &mut conv,
        json!(format!("{memory}\n公开内容")),
        "原话",
        &[],
        T,
        None,
    )?;
    db.note_dm_memory(db.record_turns(100)?[0].id, 100, 11, "甲")?;
    e.handle_message(message(1, "你还记得吗"), T)?;
    let first = request(e.start(100, &info(), T)?);
    assert!(
        json!(first.payload())
            .to_string()
            .contains("只许在甲服使用")
    );
    e.move_dm(200, 11, 2)?;
    assert!(matches!(
        e.finish(first, Ok(reply("不能送出")), T + 1.)?,
        Step::Idle
    ));
    let next = request(e.start(100, &info(), T + 2.)?);
    let payload = json!(next.payload()).to_string();
    assert!(!payload.contains("只许在甲服使用") && payload.contains("公开内容"));
    Ok(())
}

#[test]
fn editing_later_messages_does_not_cancel_an_unrelated_request() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(message(1, "第一条"), T)?;
    let first = request(e.start(100, &info(), T)?);
    e.handle_message(message(2, "第二条"), T + 1.)?;
    e.handle_edit(message(2, "改好了"), true, T + 2.)?;
    e.handle_message(message(3, "撤回这条"), T + 3.)?;
    e.handle_delete(100, &[3])?;
    assert!(matches!(
        e.finish(first, Ok(reply("收到")), T + 4.)?,
        Step::Send(_)
    ));
    let next = request(e.start(100, &info(), T + 5.)?);
    let payload = json!(next.payload()).to_string();
    assert!(
        payload.contains("收到") && payload.contains("改好了") && !payload.contains("撤回这条")
    );
    Ok(())
}

#[test]
fn blocked_retry_keeps_the_new_dm_trigger() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(dm(1, "先问"), T)?;
    let first = request(e.start(100, &personal(), T + 3.)?);
    e.handle_message(dm(2, "再问"), T + 4.)?;
    e.settings
        .set(Scope::Guild(1), "dm_daily_budget_usd", &json!(0.))?;
    let empty = Completion {
        content: String::new(),
        ..reply("")
    };
    assert!(matches!(e.finish(first, Ok(empty), T + 5.)?, Step::Send(_)));
    assert!(!e.pending(100)[0].trigger && e.pending(100)[1].trigger);
    e.settings
        .set(Scope::Guild(1), "dm_daily_budget_usd", &json!(1.))?;
    let next = request(e.start(100, &personal(), T + 8.)?);
    assert!(json!(next.payload()).to_string().contains("再问"));
    assert_eq!(db.day_stats(DAY, None, None)?.calls, 1);
    Ok(())
}

#[test]
fn paid_request_is_not_replayed_when_the_history_write_fails() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(message(1, "已付费"), T)?;
    let req = request(e.start(100, &info(), T)?);
    db.connection().execute_batch(
        "CREATE TRIGGER fail_write BEFORE INSERT ON turns BEGIN SELECT RAISE(ABORT, 'test'); END;",
    )?;
    assert!(e.finish(req, Ok(reply("不发送")), T + 1.).is_err());
    db.connection().execute_batch("DROP TRIGGER fail_write")?;
    assert_eq!(db.day_stats(DAY, None, None)?.outcomes["error"], 1);
    assert!(db.record_turns(100)?.is_empty());
    assert!(matches!(e.start(100, &info(), T + 2.)?, Step::Idle));
    e.handle_message(message(2, "继续"), T + 3.)?;
    let req = request(e.start(100, &info(), T + 3.)?);
    drop(e.finish(req, Ok(reply("恢复")), T + 4.)?);
    assert_eq!(db.day_stats(DAY, None, None)?.calls, 2);
    Ok(())
}

#[test]
fn explicit_bubble_survives_housekeeping_without_new_messages() -> Test {
    let mut cfg = AppConfig::default();
    cfg.bot.timezone = "UTC".into();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?.with_roll(|| 0.);
    e.settings
        .set(Scope::Channel(100), "bubble", &json!("high"))?;
    assert!(e.register(100, 1, None, None, None)?);
    assert!(matches!(e.start(100, &info(), T)?, Step::Idle));
    e.housekeep(T + 7200.)?;
    let req = request(e.start(100, &info(), T + 7200.)?);
    assert_eq!(req.mode(), Mode::Bubble);
    let Step::Send(mut out) = e.finish(req, Ok(reply("下午好")), T + 7201.)? else {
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
    assert_eq!(db.bubble_state(100)?.1, 1);
    Ok(())
}

#[test]
fn reminder_from_model_requires_confirmation_before_delivery() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = Engine::new(&db, &cfg, None)?;
    e.handle_message(message(1, "十分钟后提醒我"), T)?;
    let req = request(e.start(100, &info(), T)?);
    let result = Completion {
        content: r#"{"actions":[{"type":"remind","text":"休息","minutes":10}]}"#.into(),
        ..reply("")
    };
    let Step::Send(mut out) = e.finish(req, Ok(result), T + 1.)? else {
        panic!()
    };
    let Some(Outgoing::Card {
        confirm: Some(id), ..
    }) = e.next_send(&mut out)?
    else {
        panic!()
    };
    e.acknowledge(&mut out, true)?;
    assert!(db.reminders_due(T + 610.)?.is_empty());
    e.reminders.decide(id, 11, true, T + 2.)?;
    assert_eq!(db.reminders_due(T + 610.)?.len(), 1);
    assert_eq!(db.day_stats(DAY, None, None)?.calls, 1);
    Ok(())
}
