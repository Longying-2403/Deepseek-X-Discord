//! 对照 Python 的 test_reminders 和 test_reminder_delivery。时钟固定，无真实网络。
use dsbot::{
    actions::{Action, parse_actions},
    config::AppConfig,
    engine::{Engine, Step, reminders::*},
    models::{ChannelInfo, Completion, IncomingMessage},
    store::{Store, reminders::ReminderScope},
};
use serde_json::{Value, json};

type Test = rusqlite::Result<()>;
const NOW: f64 = 1_791_374_400.;
const NINE: f64 = NOW + 13. * 3600.;
const TZ: &str = "Asia/Taipei";

fn messages() -> Vec<(i32, IncomingMessage)> {
    vec![(
        1,
        IncomingMessage {
            channel_id: 100,
            guild_id: 1,
            author_id: 11,
            message_id: 101,
            author_name: "阿明".into(),
            mentions_bot: true,
            mentioned: vec![(22, "小红".into())],
            ..Default::default()
        },
    )]
}

fn round(numbered: &[(i32, IncomingMessage)]) -> ReminderRound<'_> {
    ReminderRound {
        chat: &[],
        guild_id: 1,
        channel_id: 100,
        private: false,
        enabled: true,
        kind: "mention",
        now: NOW,
        numbered,
        targets: &[1],
        deleted: &[],
        people: &[],
    }
}

fn actions(fields: Value) -> Vec<Action> {
    let mut action = json!({"type":"remind","text":"开会","at":"09:00"});
    action
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    let (actions, ok) = parse_actions(&json!({"actions":[action]}).to_string());
    assert!(ok);
    actions
}

fn request(e: &Reminders<'_>, ctx: &ReminderRound<'_>, fields: Value) -> rusqlite::Result<Card> {
    let mut cards = e.actions(ctx, &actions(fields))?;
    assert_eq!(cards.len(), 1);
    Ok(cards.pop().unwrap())
}

fn set(e: &Reminders<'_>, ctx: &ReminderRound<'_>, fields: Value) -> rusqlite::Result<i64> {
    let rid = request(e, ctx, fields)?.confirm.unwrap();
    assert!(e.decide(rid, 11, true, NOW)?.0.contains("设好了"));
    Ok(rid)
}

#[test]
fn check_b404_same_name_does_not_retarget_self() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let mut msgs = messages();
    msgs[0].1.author_name = "小红".into();
    msgs[0].1.text = "提醒 @小红 开会".into();
    let ctx = round(&msgs);
    let card = request(&engine, &ctx, json!({"who":["小红"]}))?;
    let reminder = db.reminder(card.confirm.unwrap())?.unwrap();
    assert_eq!(reminder.owner_id, 11);
    assert_eq!(reminder.targets, [(22, "小红".into())]);
    let rid = set(
        &engine,
        &ctx,
        json!({"who":["我","自己","本人","me","小红"]}),
    )?;
    assert_eq!(
        db.reminder(rid)?.unwrap().targets,
        [(11, "小红".into()), (22, "小红".into())]
    );
    Ok(())
}

#[test]
fn only_the_requesting_message_can_disambiguate_names() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let mut msgs = messages();
    let mut other = msgs[0].1.clone();
    other.message_id = 102;
    other.author_id = 44;
    other.mentioned = vec![(33, "小红".into())];
    msgs.push((2, other));
    let fields = json!({"who":["小红"]});
    let id = set(&engine, &round(&msgs), fields.clone())?;
    assert_eq!(db.reminder(id)?.unwrap().targets, [(22, "小红".into())]);
    msgs[0].1.mentioned.push((33, "小红".into()));
    let ambiguous = request(&engine, &round(&msgs), fields.clone())?;
    assert!(ambiguous.confirm.is_none() && ambiguous.text.contains("不止一个"));
    msgs[0].1.mentioned.clear();
    msgs[0].1.author_name = "小红".into();
    let ambiguous = request(&engine, &round(&msgs), fields)?;
    assert!(ambiguous.confirm.is_none() && ambiguous.text.contains("不止一个"));
    Ok(())
}

#[test]
fn verify_same_name_different_mention() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut e = Engine::new(&db, &cfg, None)?;
    let (_, mut first) = messages().pop().unwrap();
    first.text = "十分钟后提醒 @小红 开会".into();
    e.handle_message(first.clone(), NOW)?;
    let Step::Request(req) = e.start(100, &ChannelInfo::default(), NOW)? else {
        panic!("未触发模型")
    };
    first.mentioned = vec![(33, "小红".into())];
    e.handle_edit(first, true, NOW + 1.)?;
    let action = json!({"type":"remind","to":1,"text":"开会","minutes":10,"who":["小红"]});
    let result = Completion {
        content: json!({"actions":[action]}).to_string(),
        ..Default::default()
    };
    let step = e.finish(req, Ok(result.clone()), NOW + 2.)?;
    let old = db.reminder(1)?.map(|r| r.targets);
    assert!(
        !old.iter().flatten().any(|(uid, _)| *uid == 22),
        "旧收件人仍在确认卡中 {old:?}"
    );
    assert!(matches!(step, Step::Idle) && old.is_none());
    let Step::Request(again) = e.start(100, &ChannelInfo::default(), NOW + 3.)? else {
        panic!("换了收件人，应该按新消息重问");
    };
    drop(e.finish(again, Ok(result), NOW + 4.)?);
    assert_eq!(db.reminder(1)?.unwrap().targets, [(33, "小红".into())]);
    Ok(())
}

#[test]
fn clock_and_calendar_match_the_reference() {
    for at in [
        "2026-10-08 09:00",
        "2026/10/08 9:00",
        "2026-10-08T09:00:00",
        "2026年10月8日 9点",
        "10-08 09:00",
        "09:00",
        "０９：００",
    ] {
        assert_eq!(parse_when(Some(at), None, NOW, TZ), Some(NINE), "{at}");
    }
    assert_eq!(parse_when(Some("21:30"), None, NOW, TZ), Some(NOW + 5400.));
    assert_eq!(parse_when(Some("20:00"), None, NOW, TZ), Some(NOW + 86400.));
    assert!(parse_when(Some("10-01 9点"), None, NOW, TZ).unwrap() > NOW + 300. * 86400.);
    assert_eq!(
        parse_when(Some("09:00"), Some(1.5), NOW, TZ),
        Some(NOW + 90.)
    );
    for at in [
        "明天",
        "",
        "2026-13-01 09:00",
        "2026-02-30 09:00",
        "25:00",
        "soon",
        "0000-10-08 09:00",
    ] {
        assert!(parse_when(Some(at), None, NOW, TZ).is_none(), "{at}");
    }
    for m in [0., -1., f64::INFINITY, f64::NAN] {
        assert!(parse_when(None, Some(m), NOW, TZ).is_none());
    }
    assert_eq!(check_when(None, NOW), Err("时间没看懂"));
    assert_eq!(check_when(Some(NOW + 29.), NOW), Err("这个时间已经过了"));
    assert_eq!(check_when(Some(NOW + 30.), NOW), Ok(NOW + 30.));
    assert_eq!(
        check_when(Some(NOW + MAX_AHEAD + 1.), NOW),
        Err("最远只能设到一年以后")
    );
    assert_eq!(when_text(NINE, NOW, TZ), "10-08 周四 09:00（13 小时后）");
    assert_eq!(when_text(NOW - 60., NOW, TZ), "10-07 周三 19:59");
    assert_eq!(
        [45., 720., 11100., 187200.].map(span_text),
        ["45 秒", "12 分钟", "3 小时 5 分钟", "2 天 4 小时"]
    );
}

#[test]
fn daylight_saving_clock_uses_local_time() {
    let zone = "America/New_York";
    let local = |s| parse_when(Some(s), None, NOW, zone).unwrap();
    // 春季跳过的一小时用切换前的偏移，秋季的两个 01:30 取较早的一个。
    assert_eq!(local("2026-03-08 02:30"), local("2026-03-08 03:30"));
    assert_eq!(local("2026-11-01 02:30") - local("2026-11-01 01:30"), 7200.);
    let second = local("2026-11-01 01:30") + 3600.;
    assert_eq!(
        parse_when(Some("01:30"), None, second - 60., zone),
        Some(second)
    );
    assert_eq!(
        local("2026-10-08T09:00:00+08:00"),
        local("2026-10-08 09:00")
    );
}

#[test]
fn mentions_and_buttons_are_constrained() {
    assert_eq!(
        clean("  开会\n别迟到 <@123> <@&9> <@!3>", 50),
        "开会 别迟到"
    );
    let clean_text = clean("@everyone @here 开会", 50);
    assert!(!clean_text.contains("@everyone") && !clean_text.contains("@here"));
    assert_eq!(clean(&"长".repeat(500), 200).chars().count(), 200);
    assert_eq!(parse_button(&button_id(true, 12)), Some((true, 12)));
    assert_eq!(parse_button(&button_id(false, 3)), Some((false, 3)));
    for raw in [
        "",
        "dsr:ok",
        "dsr:yes:1",
        "a:ok:1",
        "dsr:no:",
        "dsr:ok:x",
        "dsr:ok:1:2",
        "dsr:ok:①",
        "dsr:ok:+1",
    ] {
        assert_eq!(parse_button(raw), None);
    }
}

#[test]
fn only_valid_targets_may_create_and_confirm() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let mut ctx = round(&msgs);
    let actions = actions(json!({"to":99,"say":"该去开会啦"}));
    ctx.kind = "proactive";
    assert!(engine.actions(&ctx, &actions)?.is_empty());
    ctx.kind = "mention";
    ctx.deleted = &[101];
    assert!(engine.actions(&ctx, &actions)?.is_empty());
    ctx.deleted = &[];
    ctx.channel_id = 200;
    assert!(engine.actions(&ctx, &actions)?.is_empty());
    ctx.channel_id = 100;
    ctx.enabled = false;
    assert!(
        engine.actions(&ctx, &actions)?[0]
            .text
            .contains("这里没开提醒")
    );
    ctx.enabled = true;
    let card = engine.actions(&ctx, &actions)?.pop().unwrap();
    assert!(
        card.text
            .contains("10-08 周四 09:00（13 小时后） 在这个频道提醒你：开会")
    );
    let rid = card.confirm.unwrap();
    assert_eq!(
        engine.decide(rid, 99, true, NOW)?,
        ("这条提醒是 阿明 设的，只有他本人能点。".into(), false)
    );
    assert_eq!(db.reminder(rid)?.unwrap().status, "pending");
    assert!(
        engine
            .decide(rid, 11, true, NOW + 60.)?
            .0
            .contains("⏰ 设好了：10-08 周四 09:00")
    );
    assert!(
        engine
            .decide(rid, 11, true, NOW + 60.)?
            .0
            .contains("已经过期")
    );
    assert!(engine.notes(100)[0].contains("阿明 点了确认"));
    assert!(engine.due(NINE - 1.)?.is_empty());
    let mut task = engine.due(NINE)?.pop().unwrap();
    assert!(engine.due(NINE)?.is_empty());
    let dispatch = task.begin(NINE, "测试服")?.unwrap();
    assert_eq!(dispatch.destination, Destination::Channel(100));
    assert_eq!(dispatch.text, "⏰ <@11> 该去开会啦");
    assert_eq!(dispatch.mentions, [11]);
    assert!(task.begin(NINE, "测试服")?.is_none());
    assert!(task.finish(Outcome::Sent, NINE)?.is_none());
    assert!(task.finish(Outcome::Rejected, NINE)?.is_none());
    engine.ack_notes(100, 1);
    assert_eq!(
        engine.notes(100),
        ["（到点了，你已经照设好的提醒在这里发了：⏰ <@11> 该去开会啦）"]
    );
    assert_eq!(db.reminder(rid)?.unwrap().status, "done");
    assert!(engine.due(NINE + 10.)?.is_empty());
    Ok(())
}

#[test]
fn check_b404_confirmation_before_deadline() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let ctx = round(&msgs);
    for delay in [1., 29., 30.] {
        let rid = request(&engine, &ctx, json!({"at":null,"in_minutes":0.5}))?
            .confirm
            .unwrap();
        let actual = engine.decide(rid, 11, true, NOW + delay)?.0;
        let reminder = db.reminder(rid)?.unwrap();
        assert_eq!(reminder.due_at, NOW + 30.);
        if delay < 30. {
            assert!(actual.contains("设好了"), "{actual}");
            assert_eq!(reminder.status, "set");
        } else {
            assert!(actual.contains("已经过了"), "{actual}");
            assert_eq!(reminder.status, "cancelled");
        }
    }
    Ok(())
}

#[test]
fn limits_validation_and_expiry_are_checked_twice() -> Test {
    let db = Store::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.remind_max_per_person = 1;
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let ctx = round(&msgs);
    for (fields, reason) in [
        (json!({"at":"明天"}), "时间没看懂"),
        (json!({"text":"<@123>"}), "没写"),
        (json!({"minutes":0.1}), "过了"),
    ] {
        let card = request(&engine, &ctx, fields)?;
        assert!(card.confirm.is_none() && card.text.contains(reason));
    }
    let pending = || request(&engine, &ctx, json!({})).map(|c| c.confirm.unwrap());
    let id = pending()?;
    engine.card_failed(id)?;
    assert_eq!(db.reminder(id)?.unwrap().status, "cancelled");
    assert!(
        engine
            .decide(pending()?, 11, false, NOW)?
            .0
            .contains("已取消")
    );
    assert!(
        engine
            .decide(pending()?, 11, true, NOW + 601.)?
            .0
            .contains("确认得太晚")
    );
    let short = request(&engine, &ctx, json!({"minutes":2}))?
        .confirm
        .unwrap();
    assert!(
        engine
            .decide(short, 11, true, NOW + 170.)?
            .0
            .contains("已经过了")
    );
    let expired = pending()?;
    engine.housekeep(NOW + 601.)?;
    assert_eq!(db.reminder(expired)?.unwrap().status, "cancelled");
    let other = pending()?;
    set(&engine, &ctx, json!({}))?;
    assert!(
        engine
            .decide(other, 11, true, NOW)?
            .0
            .contains("已经有 1 条")
    );
    assert!(request(&engine, &ctx, json!({}))?.confirm.is_none());
    assert_eq!(engine.notes(100).len(), 5);
    engine.ack_notes(100, usize::MAX);
    assert!(engine.notes(100).is_empty());
    Ok(())
}

#[test]
fn resolve_exact_targets_and_never_leak_private_reminders() -> Test {
    let db = Store::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.remind_max_targets = 2;
    cfg.engine.remind_max_per_server = 1;
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let mut ctx = round(&msgs);
    let people = vec![(23, "小红".into())];
    ctx.people = &people;
    // 只有原消息明确 @ 的 22 能消歧，频道中还有另一个叫小红的人。
    let rid = request(&engine, &ctx, json!({"who":["小红"]}))?
        .confirm
        .unwrap();
    assert_eq!(db.reminder(rid)?.unwrap().targets, [(22, "小红".into())]);
    engine.decide(rid, 11, false, NOW)?;
    let people = vec![(33, "老王".into())];
    ctx.people = &people;
    assert!(
        request(&engine, &ctx, json!({"who":["小红","老王","自己"]}))?
            .text
            .contains("最多 @ 2")
    );
    assert!(
        request(&engine, &ctx, json!({"who":["小红","不存在"]}))?
            .text
            .contains("找不到")
    );
    assert!(
        request(&engine, &ctx, json!({"who":["我","小红"],"dm":true}))?
            .text
            .contains("一次只能给一个")
    );
    let id = set(&engine, &ctx, json!({"who":["小红","我","阿明"]}))?;
    assert_eq!(
        db.reminder(id)?.unwrap().targets,
        [(22, "小红".into()), (11, "阿明".into())]
    );
    assert!(
        request(&engine, &ctx, json!({}))?
            .text
            .contains("服务器的提醒满了")
    );
    let private = set(&engine, &ctx, json!({"dm":true,"text":"看病"}))?;
    assert!(
        engine
            .cancel(private, ReminderScope::Guild(1), NOW)?
            .is_none()
    );
    assert!(engine.cancel(id, ReminderScope::Owner(22), NOW)?.is_none());
    assert!(engine.cancel(id, ReminderScope::Guild(2), NOW)?.is_none());
    assert!(
        !request(&engine, &ctx, json!({"op":"list"}))?
            .text
            .contains("看病")
    );
    assert!(
        request(&engine, &ctx, json!({"op":"cancel","text":"开"}))?
            .text
            .contains("取消了")
    );
    ctx.private = true;
    assert!(
        request(&engine, &ctx, json!({"op":"list"}))?
            .text
            .contains("看病")
    );
    assert!(
        engine
            .cancel(private, ReminderScope::Owner(11), NOW)?
            .is_some()
    );
    let dm = set(&engine, &ctx, json!({"who":["小红"],"dm":false}))?;
    assert_eq!(db.reminder(dm)?.unwrap().targets, [(11, "阿明".into())]);
    let mut task = engine.due(NINE)?.pop().unwrap();
    let dispatch = task.begin(NINE, "测试服")?.unwrap();
    assert_eq!(dispatch.destination, Destination::Channel(100));
    assert!(dispatch.mentions.is_empty());
    assert_eq!(dispatch.text, "⏰ 提醒：开会");
    assert!(task.finish(Outcome::Rejected, NINE)?.is_none());
    assert_eq!(db.reminder(dm)?.unwrap().status, "failed");
    Ok(())
}

#[test]
fn reminders_stay_bound_to_the_original_call_in_a_shared_round() -> Test {
    for (to, deleted, owner) in [
        (Some(2), false, None),
        (Some(2), true, None),
        (None, true, None),
        (Some(1), true, Some(11)),
    ] {
        let db = Store::in_memory()?;
        let cfg = AppConfig::default();
        let mut e = Engine::new(&db, &cfg, None)?;
        let (_, mut first) = messages().pop().unwrap();
        first.text = "提醒我开会".into();
        let mut second = IncomingMessage {
            message_id: 102,
            author_id: 22,
            author_name: "小红".into(),
            ..first.clone()
        };
        e.handle_message(first, NOW)?;
        e.handle_message(second.clone(), NOW)?;
        let Step::Request(req) = e.start(100, &ChannelInfo::default(), NOW)? else {
            panic!("没有收到两人的点名")
        };
        if deleted {
            e.handle_delete(100, &[102])?;
        } else {
            second.text = "不用提醒了".into();
            e.handle_edit(second, true, NOW + 1.)?;
        }
        let action = json!({"type":"remind","to":to,"text":"开会","minutes":10});
        let output = Completion {
            content: json!({"actions":[action]}).to_string(),
            ..Default::default()
        };
        let _ = e.finish(req, Ok(output), NOW + 2.)?;
        assert_eq!(
            db.reminder(1)?.map(|r| r.owner_id),
            owner,
            "{to:?} {deleted}"
        );
    }
    Ok(())
}

fn prompt_after_move(engine: &mut Engine<'_>, at: f64) -> rusqlite::Result<String> {
    let (_, mut msg) = messages().pop().unwrap();
    msg.private = true;
    msg.guild_id = 2;
    msg.text = "换服后的消息".into();
    engine.handle_message(msg, at)?;
    let info = ChannelInfo {
        dm_user: Some(11),
        dm_with: Some("阿明".into()),
        ..Default::default()
    };
    let Step::Request(req) = engine.start(100, &info, at + 15.)? else {
        panic!()
    };
    let payload = json!(req.payload()).to_string();
    assert!(payload.contains("换服后的消息"));
    Ok(payload)
}

#[test]
fn private_delivery_after_move_keeps_origin_out_of_new_prompt() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    engine.move_dm(100, 11, 1)?;
    let mut msgs = messages();
    msgs[0].1.private = true;
    let mut ctx = round(&msgs);
    ctx.private = true;
    let id = set(&engine.reminders, &ctx, json!({"text":"旧服准时提醒"}))?;
    let late = set(
        &engine.reminders,
        &ctx,
        json!({"text":"旧服错过提醒","minutes":1}),
    )?;
    engine.move_dm(100, 11, 2)?;
    ctx.guild_id = 2;
    set(
        &engine.reminders,
        &ctx,
        json!({"text":"新服预约","minutes":900}),
    )?;

    let mut task = engine.reminders.due(NINE)?.pop().unwrap();
    assert_eq!(db.reminder(late)?.unwrap().status, "missed");
    let dispatch = task.begin(NINE, "新服")?.unwrap();
    assert_eq!(dispatch.destination, Destination::Channel(100));
    assert!(dispatch.mentions.is_empty());
    assert_eq!(dispatch.text, "⏰ 提醒：旧服准时提醒");
    assert!(task.finish(Outcome::Sent, NINE)?.is_none());
    let record = db.reminder(id)?.unwrap();
    assert_eq!(record.status, "done");
    assert_eq!(record.guild_id, 1);

    let payload = prompt_after_move(&mut engine, NINE + 1.)?;
    assert!(payload.contains("新服预约"));
    assert!(!payload.contains("旧服"));
    Ok(())
}

#[test]
fn queued_private_notes_are_checked_again_when_building_the_prompt() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    db.switch_dm(100, 11, 1)?;
    let mut msgs = messages();
    msgs[0].1.private = true;
    let mut ctx = round(&msgs);
    ctx.private = true;
    set(&engine.reminders, &ctx, json!({"text":"旧服已排队"}))?;
    assert_eq!(engine.reminders.notes(100).len(), 1);

    // 直接变更持久化归属，保留内存队列，验证读取时也检查来源。
    db.switch_dm(100, 11, 2)?;
    assert!(engine.reminders.notes(100).is_empty());
    assert!(!prompt_after_move(&mut engine, NOW)?.contains("旧服已排队"));
    Ok(())
}

#[test]
fn old_dm_buttons_and_cancellations_do_not_replace_current_notes() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    engine.move_dm(100, 11, 1)?;
    let mut msgs = messages();
    msgs[0].1.private = true;
    let mut ctx = round(&msgs);
    ctx.private = true;
    let e = engine.reminders.clone();
    let pending = || request(&e, &ctx, json!({"text":"旧服待确认"})).map(|c| c.confirm.unwrap());
    let (yes, no, expired, failed) = (pending()?, pending()?, pending()?, pending()?);
    set(&e, &ctx, json!({"text":"旧服关键词取消"}))?;
    engine.move_dm(100, 11, 2)?;
    ctx.guild_id = 2;
    set(&e, &ctx, json!({"text":"新服预约"}))?;
    let expected = e.notes(100);
    assert_eq!(expected.len(), 1);
    e.decide(yes, 11, true, NOW)?;
    e.decide(no, 11, false, NOW)?;
    e.decide(expired, 11, true, NOW + 601.)?;
    e.card_failed(failed)?;
    assert!(e.cancel(yes, ReminderScope::Owner(11), NOW)?.is_some());
    let cancelled = request(&e, &ctx, json!({"op":"cancel","text":"关键词"}))?;
    assert!(cancelled.text.contains("旧服关键词取消"));
    assert_eq!(e.notes(100), expected);
    Ok(())
}

#[test]
fn dm_timeout_does_not_trigger_public_fallback() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let ctx = round(&msgs);
    for outcome in [Outcome::Sent, Outcome::Rejected, Outcome::Uncertain] {
        let id = set(
            &engine,
            &ctx,
            json!({"who":["小红"],"dm":true,"text":"交报告"}),
        )?;
        let mut task = engine.due(NINE)?.pop().unwrap();
        let dispatch = task.begin(NINE, "测试服")?.unwrap();
        assert_eq!(dispatch.destination, Destination::Dm(22));
        assert_eq!(
            dispatch.text,
            "⏰ 提醒：交报告（阿明 在「测试服」让我提醒你的）"
        );
        let fallback = task.finish(outcome, NINE + 30.)?;
        if outcome == Outcome::Rejected {
            let dispatch = fallback.unwrap();
            assert_eq!(dispatch.destination, Destination::Channel(100));
            assert_eq!(dispatch.mentions, [22]);
            assert_eq!(
                dispatch.text,
                "⏰ <@22> 提醒：交报告（阿明 让我提醒的）（私信发不出去，在这里说）"
            );
            assert!(task.finish(Outcome::Sent, NINE + 30.)?.is_none());
        } else {
            assert!(fallback.is_none());
        }
        let status = if outcome == Outcome::Uncertain {
            "uncertain"
        } else {
            "done"
        };
        assert_eq!(db.reminder(id)?.unwrap().status, status);
    }
    assert_eq!(db.reminders_of(11, Some(NINE))?.len(), 1);
    assert!(db.reminders_due(NINE + 10.)?.is_empty());
    Ok(())
}

#[test]
fn cancellation_before_and_after_send_are_recoverable() -> Test {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reminders.sqlite3");
    let db = Store::open(&path)?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let ctx = round(&msgs);
    let id = set(&engine, &ctx, json!({}))?;
    drop(engine.due(NINE)?);
    assert_eq!(db.reminder(id)?.unwrap().status, "set");
    let mut queued = engine.due(NINE)?.pop().unwrap();
    assert!(engine.cancel(id, ReminderScope::Owner(11), NINE)?.is_some());
    assert!(queued.begin(NINE, "")?.is_none());
    drop(queued);
    let next = set(&engine, &ctx, json!({}))?;
    let mut sending = engine.due(NINE)?.pop().unwrap();
    assert!(sending.begin(NINE, "")?.is_some());
    assert_eq!(db.reminder(next)?.unwrap().status, "sending");
    assert!(
        engine
            .cancel(next, ReminderScope::Owner(11), NINE)?
            .is_none()
    );
    drop(sending);
    drop(engine);
    drop(db);
    let db = Store::open_at(&path, NINE + 60.)?;
    assert_eq!(db.reminder(next)?.unwrap().status, "uncertain");
    assert!(db.reminders_due(NINE + 60.)?.is_empty());
    Ok(())
}

#[test]
fn late_delivery_and_missed_history() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Reminders::new(&db, &cfg);
    let msgs = messages();
    let ctx = round(&msgs);
    set(&engine, &ctx, json!({}))?;
    let mut late = engine.due(NINE + 120.)?.pop().unwrap();
    assert!(
        late.begin(NINE + 120., "")?
            .unwrap()
            .text
            .contains("晚了 2 分钟")
    );
    late.finish(Outcome::Sent, NINE + 120.)?;
    let missed = set(&engine, &ctx, json!({}))?;
    let later = NINE + 7. * 3600.;
    assert!(engine.due(later)?.is_empty());
    assert_eq!(db.reminder(missed)?.unwrap().status, "missed");
    assert!(db.reminders_of(11, None)?.is_empty());
    assert_eq!(db.reminders_of(11, Some(later - KEEP_SECONDS))?.len(), 1);
    assert!(
        engine
            .cancel(missed, ReminderScope::Owner(11), later)?
            .is_some()
    );
    engine.housekeep(later + 8. * 86400.)?;
    assert!(db.reminder(missed)?.is_none());
    Ok(())
}

#[derive(serde::Deserialize)]
struct Flow {
    fields: Value,
    result: String,
    private: bool,
    delay: f64,
    expected: Value,
}

#[derive(serde::Deserialize)]
struct ClockCase(
    Option<String>,
    Option<f64>,
    Option<f64>,
    Option<String>,
    Option<String>,
);

#[derive(serde::Deserialize)]
struct Cases {
    now: f64,
    times: Vec<ClockCase>,
    clean: Vec<(String, String)>,
    flows: Vec<Flow>,
}

fn replay(c: &Flow) -> rusqlite::Result<Value> {
    let db = Store::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.bot.timezone = "UTC".into();
    let engine = Reminders::new(&db, &cfg);
    let mut msgs = messages();
    msgs[0].1.private = c.private;
    if c.private {
        db.switch_dm(100, 11, 1)?;
    }
    let mut ctx = round(&msgs);
    ctx.private = c.private;
    let action = request(&engine, &ctx, c.fields.clone())?;
    let rid = action.confirm;
    let mut cards = vec![json!([action.text, rid])];
    let mut sent = Vec::new();
    let mut decision = None;
    let mut record = None;
    if let Some(id) = rid {
        if c.result == "no_buttons" {
            engine.card_failed(id)?;
        } else {
            ctx.now += if c.result == "expired" { 601. } else { 1. };
            let actor = if c.result == "other" { 99 } else { 11 };
            decision = Some(engine.decide(id, actor, c.result != "decline", ctx.now)?);
            if c.result == "cancel" {
                for op in ["list", "cancel", "list"] {
                    let reply = request(&engine, &ctx, json!({"op":op,"text":"开"}))?;
                    cards.push(json!([reply.text, reply.confirm]));
                }
            }
            let now = db.reminder(id)?.unwrap().due_at + c.delay;
            for mut delivery in engine.due(now)? {
                let mut dispatch = delivery.begin(now, "测试服")?;
                while let Some(msg) = dispatch {
                    let (kind, to, outcome) = match msg.destination {
                        Destination::Dm(user) => (
                            "dm",
                            user,
                            match c.result.as_str() {
                                "reject_dm" => Outcome::Rejected,
                                "uncertain" => Outcome::Uncertain,
                                _ => Outcome::Sent,
                            },
                        ),
                        Destination::Channel(channel) => (
                            "channel",
                            channel,
                            if c.result == "reject" {
                                Outcome::Rejected
                            } else {
                                Outcome::Sent
                            },
                        ),
                    };
                    sent.push(json!([kind, to, msg.text, msg.mentions]));
                    dispatch = delivery.finish(outcome, now)?;
                }
            }
        }
        record = db.reminder(id)?;
    }
    Ok(
        json!({"cards":cards,"sent":sent,"decision":decision,"notes":engine.notes(100),"record":record}),
    )
}

#[test]
fn python_reference() -> Result<(), Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("DSBOT_REMINDERS_CASES") else {
        return Ok(());
    };
    let cases: Cases = serde_json::from_slice(&std::fs::read(path)?)?;
    assert_eq!(cases.now, NOW);
    assert!(!cases.times.is_empty() && !cases.clean.is_empty() && !cases.flows.is_empty());
    let count = cases.times.len() + cases.clean.len() + cases.flows.len();
    for ClockCase(at, minutes, expected, problem, description) in cases.times {
        let due = parse_when(at.as_deref(), minutes, NOW, "UTC");
        assert_eq!(due, expected);
        assert_eq!(check_when(due, NOW).err(), problem.as_deref());
        assert_eq!(due.map(|ts| when_text(ts, NOW, "UTC")), description);
    }
    for (text, expected) in cases.clean {
        assert_eq!(clean(&text, 200), expected);
    }
    for flow in cases.flows {
        assert_eq!(replay(&flow)?, flow.expected, "{} 提醒流程", flow.result);
    }
    println!("{count} 组提醒时间、清理、确认、取消和到点投递一致");
    Ok(())
}

#[test]
fn check_b404_deleting_request_before_card_submission() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut e = Engine::new(&db, &cfg, None)?;
    let (_, mut msg) = messages().pop().unwrap();
    msg.text = "十分钟后提醒我面试".into();
    e.handle_message(msg, NOW)?;
    let Step::Request(r) = e.start(100, &ChannelInfo::default(), NOW)? else {
        panic!("没有触发")
    };
    let c = Completion {
        content: json!({"actions":[{"type":"remind","to":1,"text":"面试","minutes":10}]})
            .to_string(),
        ..Default::default()
    };
    let Step::Send(mut out) = e.finish(r, Ok(c), NOW + 1.)? else {
        panic!("没有生成确认卡")
    };
    e.handle_delete(100, &[101])?;
    let queued = matches!(
        e.next_send(&mut out)?,
        Some(dsbot::engine::Outgoing::Card {
            confirm: Some(_),
            ..
        })
    );
    let pending = db.reminder(1)?.is_some_and(|r| r.status == "pending");
    assert!(
        !queued && !pending,
        "可取出确认卡={queued}，仍待确认={pending}"
    );
    Ok(())
}

#[test]
fn withdrawing_one_caller_keeps_the_other_confirmation_card() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut e = Engine::new(&db, &cfg, None)?;
    let (_, mut first) = messages().pop().unwrap();
    first.text = "提醒我面试".into();
    let second = IncomingMessage {
        message_id: 102,
        author_id: 22,
        author_name: "小红".into(),
        text: "提醒我开会".into(),
        ..first.clone()
    };
    e.handle_message(first, NOW)?;
    e.handle_message(second, NOW)?;
    let Step::Request(req) = e.start(100, &ChannelInfo::default(), NOW)? else {
        panic!("没有收到两人的点名")
    };
    let c = Completion {
        content: json!({"actions":[
            {"type":"remind","to":1,"text":"面试","minutes":10},
            {"type":"remind","text":"开会","minutes":15}
        ]})
        .to_string(),
        ..Default::default()
    };
    let Step::Send(mut out) = e.finish(req, Ok(c), NOW + 1.)? else {
        panic!("没有生成确认卡")
    };
    e.handle_delete(100, &[101])?;
    let Some(dsbot::engine::Outgoing::Card {
        confirm: Some(id), ..
    }) = e.next_send(&mut out)?
    else {
        panic!("没有给小红保留确认卡")
    };
    assert_eq!(db.reminder(id)?.unwrap().owner_id, 22);
    assert_eq!(db.reminder(1)?.unwrap().status, "cancelled");
    assert!(e.reminders.notes(100).is_empty());
    e.acknowledge(&mut out, true)?;
    assert!(e.next_send(&mut out)?.is_none());
    Ok(())
}
