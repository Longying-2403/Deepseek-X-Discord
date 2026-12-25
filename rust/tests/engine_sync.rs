//! 对应 tests/test_chatsync*.py 中的会话隔离、历史、来源、拒绝和重启场景。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outbox, Outgoing, Request, Step},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage},
    prompts::PASSIVE_REJECTED,
    settings::Scope,
    store::{Store, sync::SyncError},
};
use serde_json::{Value, json};
type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const A: u64 = 100;
const B: u64 = 200;
const C: u64 = 300;

fn place(guild: u64, name: &str) -> ChannelPlace {
    ChannelPlace {
        guild_id: guild,
        name: name.into(),
        public: true,
        ..Default::default()
    }
}
fn msg(id: u64, channel: u64, text: &str, call: bool) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        channel_id: channel,
        guild_id: if channel == B { 2 } else { 1 },
        author_id: channel + 11,
        author_name: if channel == B { "小红" } else { "阿明" }.into(),
        mentions_bot: call,
        text: text.into(),
        ..Default::default()
    }
}
fn info() -> ChannelInfo {
    ChannelInfo {
        bot_name: "小D".into(),
        ..Default::default()
    }
}
fn request(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(req) = step else {
        panic!("没有模型请求")
    };
    req
}
fn reply(text: &str) -> Completion {
    Completion {
        content: json!({"actions":[{"type":"reply","messages":[text]}]}).to_string(),
        ..Default::default()
    }
}
fn world<'a>(db: &'a Store, cfg: &'a AppConfig) -> rusqlite::Result<Engine<'a>> {
    let mut e = Engine::new(db, cfg, None)?;
    e.set_place(A, place(1, "闲聊"), "主服")?;
    e.set_place(B, place(2, "大厅"), "别的服")?;
    e.set_place(C, place(1, "游戏"), "主服")?;
    Ok(e)
}
fn say(e: &mut Engine<'_>, id: u64, channel: u64, text: &str, at: f64) -> rusqlite::Result<Value> {
    assert!(e.handle_message(msg(id, channel, text, true), at)?);
    let req = request(e.start(channel, &info(), at)?);
    let payload = json!(req.payload());
    drop(e.finish(req, Ok(reply("好呀")), at + 1.)?);
    Ok(payload)
}
fn history(db: &Store, key: i64) -> rusqlite::Result<String> {
    Ok(db
        .record_turns(key)?
        .into_iter()
        .map(|t| t.content.to_string())
        .collect::<Vec<_>>()
        .join("\n"))
}

fn check_quote_withdrawal(original: &str, ask: &str, answer: &str) -> Test {
    for queued in [false, true] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, original, T)?;
        e.handle_message(msg(2, A, ask, true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        assert!(json!(r.payload()).to_string().contains(original));
        if !queued {
            e.handle_delete(B, &[1])?;
        }
        let step = e.finish(r, Ok(reply(answer)), T + 3.)?;
        if queued {
            e.handle_delete(B, &[1])?;
            assert_eq!(delivered(&mut e, sending(step))?, ["2⚠️"]);
        } else {
            assert!(matches!(step, Step::Idle));
            let again = request(e.start(A, &info(), T + 4.)?);
            assert!(!json!(again.payload()).to_string().contains(answer));
        }
        assert!(!history(&db, key)?.contains(answer));
    }
    Ok(())
}

#[test]
fn verify_short_withdrawal() -> Test {
    check_quote_withdrawal("待撤回", "刚才聊什么", "待撤回")
}

#[test]
fn verify_partial_withdrawal() -> Test {
    check_quote_withdrawal(
        "活动需要提前一小时到场，请勿迟到，最后再告诉你签到暗号是紫荆花园",
        "问一下刚才说什么",
        "签到暗号是紫荆花园",
    )
}

#[test]
fn verify_asking_does_not_supply_the_answer() -> Test {
    check_quote_withdrawal(
        "嘉宾签到暗号是紫荆花园",
        "嘉宾签到暗号是什么",
        "嘉宾签到暗号是紫荆花园",
    )
}

#[test]
fn repeating_only_the_local_question_is_still_allowed() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.link_channels(A, B, T)?;
    say(&mut e, 1, B, "嘉宾签到暗号是紫荆花园", T)?;
    e.handle_message(msg(2, A, "嘉宾签到暗号是什么", true), T + 2.)?;
    let r = request(e.start(A, &info(), T + 2.)?);
    e.handle_delete(B, &[1])?;
    let text = "嘉宾签到暗号是什么？我不知道";
    let out = sending(e.finish(r, Ok(reply(text)), T + 3.)?);
    assert_eq!(delivered(&mut e, out)?, [text]);
    Ok(())
}

// B 的消息由 A 的回答带进 C 的近期摘录。B 另外那条消息没有被 A 引用。
const CITED: &str = "我家在南京路八号";
const OTHER: &str = "明天在空中花园喝茶";

fn indirect_request<'a>(
    e: &mut Engine<'a>,
) -> Result<Box<Request<'a>>, Box<dyn std::error::Error>> {
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    e.link_channels(A, B, T)?;
    say(e, 1, B, CITED, T)?;
    say(e, 2, B, OTHER, T + 2.)?;
    e.handle_message(msg(3, A, "他们在聊什么", true), T + 4.)?;
    let r = request(e.start(A, &info(), T + 4.)?);
    let payload = json!(r.payload()).to_string();
    assert!(payload.contains(CITED) && payload.contains(OTHER));
    let out = sending(e.finish(r, Ok(reply(CITED)), T + 5.)?);
    assert_eq!(delivered(e, out)?, [CITED]);
    let same = IncomingMessage {
        author_id: A + 11,
        ..msg(4, C, "在吗", true)
    };
    e.handle_message(same, T + 10.)?;
    let r = request(e.start(C, &info(), T + 10.)?);
    let payload = json!(r.payload()).to_string();
    assert!(payload.contains(CITED) && !payload.contains(OTHER));
    Ok(r)
}

#[test]
fn verify_indirect_quotation_after_withdrawal() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let r = indirect_request(&mut e)?;
    e.handle_delete(B, &[1])?;
    assert!(matches!(
        e.finish(r, Ok(reply(CITED)), T + 11.)?,
        Step::Idle
    ));
    let retry = request(e.start(C, &info(), T + 12.)?);
    assert!(!json!(retry.payload()).to_string().contains(CITED));
    Ok(())
}

#[test]
fn queued_indirect_quotation_tracks_only_the_cited_message() -> Test {
    for mid in [1, 2] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let r = indirect_request(&mut e)?;
        let both = Completion {
            content: json!({"actions":[{"type":"reply","messages":[CITED, "晚安"]}]}).to_string(),
            ..Default::default()
        };
        let out = sending(e.finish(r, Ok(both), T + 11.)?);
        e.handle_delete(B, &[mid])?;
        let expected = if mid == 1 {
            vec!["晚安"]
        } else {
            vec![CITED, "晚安"]
        };
        assert_eq!(delivered(&mut e, out)?, expected);
    }
    Ok(())
}

#[test]
fn public_text_channels_only_and_no_implicit_permission_on_restart() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    for invalid in [
        ChannelPlace {
            public: false,
            ..place(2, "隐藏")
        },
        ChannelPlace {
            dm: true,
            ..place(2, "私信")
        },
        ChannelPlace {
            private_thread: true,
            ..place(2, "私密帖子")
        },
        ChannelPlace {
            parent_id: Some(A),
            ..place(2, "帖子")
        },
    ] {
        e.set_place(B, invalid, "别的服")?;
        assert!(matches!(
            e.link_channels(A, B, T),
            Err(SyncError::Unavailable)
        ));
    }
    e.set_place(B, place(2, "大厅"), "别的服")?;
    e.link_channels(A, B, T)?;
    drop(e);
    let mut cold = Engine::new(&db, &cfg, None)?;
    assert!(!cold.handle_message(msg(1, B, "未经确认", true), T)?);
    cold.set_place(B, place(2, "大厅"), "别的服")?;
    assert!(cold.handle_message(msg(2, B, "公开的消息", true), T)?);
    let req = request(cold.start(B, &info(), T)?);
    assert!(!json!(req.payload()).to_string().contains("未经确认"));
    Ok(())
}

#[test]
fn passive_head_precedes_current_round_and_cannot_receive_foreign_pings() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let key = e.link_channels(A, B, T)?;
    for (id, text, call) in [
        (10, "先聊游戏", false),
        (11, "叫你", true),
        (12, "接着聊", false),
    ] {
        assert_eq!(e.handle_message(msg(id, B, text, call), T)?, call);
    }
    e.handle_message(msg(20, A, "主服在问", true), T)?;
    let req = request(e.start(A, &info(), T)?);
    let p = json!(req.payload());
    let system = p["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("#大厅（「别的服」服务器）") && system.contains("#闲聊（「主服」服务器）")
    );
    let passive = p["messages"][1]["content"].as_str().unwrap();
    assert!(
        passive.contains("#1 小红：先聊游戏")
            && !passive.contains("小红：叫你")
            && !passive.contains("接着聊")
    );
    assert!(
        p["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("#2 阿明")
    );
    assert_eq!(e.pending(B).len(), 2);
    assert!(matches!(e.start(B, &info(), T)?, Step::Idle));
    assert!(matches!(e.unlink_channel(B, T), Err(SyncError::Busy)));
    let result = Completion {
        content: json!({"actions":[
            {"type":"reply","to":1,"messages":["回那边"]},
            {"type":"react","to":1,"emoji":"👋"},
            {"type":"reply","to":2,"messages":["回这里"]},
            {"type":"react","to":2,"emoji":"😀"}
        ]})
        .to_string(),
        ..Default::default()
    };
    let Step::Send(mut out) = e.finish(req, Ok(result), T + 1.)? else {
        panic!()
    };
    assert_eq!(out.channel(), A);
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text {
            reply_to: None,
            ping: false,
            ..
        })
    ));
    e.acknowledge(&mut out, true)?;
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text {
            reply_to: Some(20),
            ping: true,
            ..
        })
    ));
    e.acknowledge(&mut out, true)?;
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::React { message_id: 20, .. })
    ));
    e.acknowledge(&mut out, true)?;
    assert!(e.next_send(&mut out)?.is_none());
    let req = request(e.start(B, &info(), T + 2.)?);
    let content = json!(req.payload())["messages"][5]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.contains("叫你") && content.contains("接着聊"));
    assert_eq!(
        db.load_msg_origins(key)?.into_values().collect::<Vec<_>>(),
        [B as i64, A as i64]
    );
    assert_eq!(db.load_unvetted(key)?, Default::default());
    Ok(())
}

#[test]
fn prelink_chatter_stays_local_and_disconnect_takes_back_only_own_part() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    say(&mut e, 1, A, "昨天火锅", T)?;
    e.handle_message(msg(2, A, "连通前闲聊", false), T + 2.)?;
    e.handle_message(msg(3, A, "等点名", true), T + 3.)?;
    let key = e.link_channels(A, B, T + 4.)?;
    assert_eq!(e.pending(A).len(), 1);
    assert_eq!(db.next_short_id(key)?, 3);
    assert!(!db.load_unvetted(A as i64)?.0.is_empty());
    let req = request(e.start(A, &info(), T + 5.)?);
    let p = json!(req.payload());
    let system = p["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("昨天火锅")
            && system.contains("连通前闲聊")
            && system.contains("小D：好呀")
    );
    assert_eq!(p["messages"].as_array().unwrap().len(), 2);
    drop(e.finish(req, Ok(reply("知道啦")), T + 6.)?);
    assert_eq!(db.load_unvetted(A as i64)?, Default::default());
    let there = say(&mut e, 4, B, "别的服自己的部分", T + 7.)?.to_string();
    assert!(!there.contains("昨天火锅") && !there.contains("连通前闲聊"));
    assert!(there.contains("等点名") && there.contains("知道啦"));
    assert_eq!(e.unlink_channel(B, T + 8.)?.1, [B as i64, A as i64]);
    let own = history(&db, A as i64)?;
    assert!(
        own.contains("昨天火锅") && own.contains("等点名") && !own.contains("别的服自己的部分")
    );
    let other = history(&db, B as i64)?;
    assert!(other.contains("别的服自己的部分") && !other.contains("等点名"));
    assert_eq!(db.next_short_id(A as i64)?, 5);
    assert!(db.record_turns(key)?.is_empty());
    Ok(())
}

#[test]
fn private_change_hides_new_name_and_cancels_the_previous_response() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let key = e.link_channels(A, B, T)?;
    say(&mut e, 1, B, "公开原话", T)?;
    e.handle_message(msg(2, B, "等响应", true), T + 2.)?;
    let req = request(e.start(B, &info(), T + 2.)?);
    e.set_place(
        B,
        ChannelPlace {
            public: false,
            ..place(2, "隐藏管理区")
        },
        "别的服",
    )?;
    assert!(matches!(
        e.finish(req, Ok(reply("不应写入")), T + 3.)?,
        Step::Idle
    ));
    e.handle_edit(msg(1, B, "改后私密正文", true), true, T + 4.)?;
    assert!(!e.handle_message(msg(3, B, "不要带走", false), T + 5.)?);
    let p = say(&mut e, 4, A, "最近聊的", T + 6.)?.to_string();
    assert!(p.contains("#大厅") && !p.contains("隐藏管理区") && !p.contains("不要带走"));
    let body = history(&db, key)?;
    assert!(
        body.contains("已删除")
            && !body.contains("公开原话")
            && !body.contains("改后私密正文")
            && !body.contains("不应写入")
    );
    Ok(())
}

#[test]
fn edits_and_implicit_turns_survive_restart_until_accepted_or_rejected() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("chat");
    let cfg = AppConfig::default();
    let key;
    {
        let db = Store::open(&path)?;
        let mut e = world(&db, &cfg)?;
        key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, "原文", T)?;
        e.handle_edit(msg(1, B, "待审核编辑", true), true, T + 2.)?;
        e.handle_message(msg(2, B, "尚未通过的闲聊", false), T + 3.)?;
        e.handle_message(msg(3, A, "新问题", true), T + 4.)?;
        let req = request(e.start(A, &info(), T + 4.)?);
        drop(e.finish(
            req,
            Err(Failure::Rejected {
                status: Some(503),
                usage: None,
            }),
            T + 5.,
        )?);
        let (turns, edits) = db.load_unvetted(key)?;
        assert_eq!(turns.len(), 1);
        assert!(edits.contains(&1));
    }
    let db = Store::open(&path)?;
    let mut e = world(&db, &cfg)?;
    e.handle_message(msg(4, A, "其他问题", true), T + 100.)?;
    let req = request(e.start(A, &info(), T + 100.)?);
    let input = json!(req.payload()).to_string();
    assert!(input.contains("待审核编辑") && input.contains("尚未通过的闲聊"));
    drop(e.finish(
        req,
        Err(Failure::Rejected {
            status: Some(400),
            usage: None,
        }),
        T + 101.,
    )?);
    let body = history(&db, key)?;
    assert!(body.contains("已删除") && body.contains(PASSIVE_REJECTED));
    assert!(!body.contains("待审核编辑") && !body.contains("尚未通过的闲聊"));
    assert_eq!(db.load_unvetted(key)?, Default::default());
    Ok(())
}

#[test]
fn adding_a_foreign_channel_scrubs_private_context_and_rolls_back_on_marker_failure() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let key = e.link_channels(A, C, T)?;
    let mut conv = db.load_conversation(key, 0)?;
    let cards =
        dsbot::render::render_cards(&[("小红".to_string(), Some("仅主服能看的卡".to_string()))]);
    let request = format!("{}\n#1 小红：这句可以留", cards.join("\n"));
    let result = json!({"actions":[{"type":"who","name":"只在这里查"}]}).to_string();
    db.append_round(
        &mut conv,
        json!(request),
        &result,
        &[],
        T + 1.,
        Some(A as i64),
    )?;
    db.connection().execute_batch(
        "CREATE TRIGGER reject_marker BEFORE INSERT ON chat_sync_scrub BEGIN SELECT RAISE(ABORT,'test'); END;"
    )?;
    assert!(e.link_channels(B, A, T + 2.).is_err());
    assert_eq!(db.sync_of(B as i64)?, None);
    db.connection()
        .execute_batch("DROP TRIGGER reject_marker")?;
    db.connection().execute_batch(
        "CREATE TRIGGER reject_scrub BEFORE UPDATE ON turns BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(e.link_channels(B, A, T + 3.).is_err());
    assert!(db.pending_scrub(key)?.is_some());
    assert!(!e.handle_message(msg(10, B, "不应该被接收", true), T + 4.)?);
    db.connection().execute_batch("DROP TRIGGER reject_scrub")?;
    assert!(e.scrub_syncs()? > 0);
    assert_eq!(e.scrub_syncs()?, 0);
    assert!(db.pending_scrub(key)?.is_none());
    let input = say(&mut e, 11, B, "这次呢", T + 5.)?.to_string();
    assert!(
        input.contains("这句可以留")
            && !input.contains("仅主服能看的卡")
            && !input.contains("只在这里查")
    );
    Ok(())
}

#[test]
fn linked_edits_and_deletes_abort_stale_compaction_and_preserve_later_mentions() -> Test {
    use dsbot::engine::compact::Mode;
    for edit in [false, true] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, "不该进入摘要", T)?;
        say(&mut e, 2, A, "保留", T + 2.)?;
        say(&mut e, 3, A, "再留", T + 4.)?;
        let task = e
            .maintain(A, &info(), Mode::Force, T + 6.)?
            .expect("需要压缩");
        assert!(e.handle_message(msg(4, B, "等回复", true), T + 7.)?);
        assert!(matches!(e.start(B, &info(), T + 7.)?, Step::Idle));
        if edit {
            e.handle_edit(msg(1, B, "改后内容", true), true, T + 8.)?;
        } else {
            e.handle_delete(B, &[1])?;
        }
        let result = Completion {
            content: "过时摘要".into(),
            ..Default::default()
        };
        assert!(e.finish_maintenance(task, Ok(result), T + 9.)?.is_none());
        let conv = db.load_conversation(key, 0)?;
        assert!(conv.summary.is_none() && conv.turns.len() == 6);
        let next = request(e.start(B, &info(), T + 10.)?);
        let rendered = json!(next.payload()).to_string();
        assert!(
            rendered.contains("等回复")
                && !rendered.contains("不该进入摘要")
                && !rendered.contains("过时摘要")
        );
    }
    Ok(())
}

#[test]
fn old_edit_reverted_before_the_next_mention_does_not_reveal_its_text() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.link_channels(A, B, T)?;
    say(&mut e, 1, B, "周末聚会", T)?;
    for i in 1..=5_u64 {
        say(&mut e, i + 1, A, "闲聊", T + 65. * i as f64)?;
    }
    e.handle_edit(msg(1, B, "被撤回的地址", true), true, T + 330.)?;
    e.handle_edit(msg(1, B, "周末聚会", true), true, T + 331.)?;
    let p = say(&mut e, 8, A, "问问", T + 400.)?;
    assert!(!p.to_string().contains("被撤回的地址"));
    Ok(())
}

#[test]
fn truncated_prelink_digest_is_not_full_approval_for_the_original_history() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.handle_message(msg(1, B, "这句话没带到", false), T)?;
    for i in 2..=12 {
        e.handle_message(msg(i, B, &format!("{i} {}", "闲聊".repeat(200)), false), T)?;
    }
    e.link_channels(A, B, T + 1.)?;
    let payload = say(&mut e, 13, B, "继续", T + 2.)?.to_string();
    assert!(!payload.contains("这句话没带到"));
    assert_eq!(db.load_unvetted(B as i64)?.0.len(), 1);
    drop(e);
    let mut e = world(&db, &cfg)?;
    e.unlink_channel(B, T + 4.)?;
    e.handle_message(msg(14, B, "重新问", true), T + 5.)?;
    let req = request(e.start(B, &info(), T + 5.)?);
    assert!(json!(req.payload()).to_string().contains("这句话没带到"));
    drop(e.finish(
        req,
        Err(Failure::Rejected {
            status: Some(400),
            usage: None,
        }),
        T + 6.,
    )?);
    let body = history(&db, B as i64)?;
    assert!(body.contains(PASSIVE_REJECTED) && !body.contains("这句话没带到"));
    assert_eq!(db.load_unvetted(B as i64)?, Default::default());
    Ok(())
}

#[test]
fn clearing_one_origin_keeps_the_others_pending_after_restart() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let key = e.link_channels(A, B, T)?;
    e.link_channels(C, A, T)?;
    e.handle_message(msg(1, B, "清理来源", false), T)?;
    e.handle_message(msg(2, C, "保留来源", false), T)?;
    e.handle_message(msg(3, A, "补进记录", true), T)?;
    let req = request(e.start(A, &info(), T)?);
    drop(e.finish(
        req,
        Err(Failure::Rejected {
            status: Some(503),
            usage: None,
        }),
        T + 1.,
    )?);
    assert_eq!(db.load_unvetted(key)?.0.len(), 2);
    drop(e);
    let mut e = world(&db, &cfg)?;
    e.reset_channel(B)?;
    assert_eq!(db.load_unvetted(key)?.0.len(), 1);
    let body = history(&db, key)?;
    assert!(body.contains("保留来源") && !body.contains("清理来源"));
    let p = say(&mut e, 4, A, "这次能看到吗", T + 100.)?.to_string();
    assert!(p.contains("保留来源") && !p.contains("清理来源"));
    assert_eq!(db.load_unvetted(key)?, Default::default());
    Ok(())
}

#[test]
fn edits_reach_both_copies_and_clear_removes_a_former_origin() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    let key = e.link_channels(A, B, T)?;
    assert_eq!(e.link_channels(C, A, T + 1.)?, key);
    say(&mut e, 1, B, "别的服的事", T + 2.)?;
    say(&mut e, 2, A, "主服的事", T + 4.)?;
    assert_eq!(e.unlink_channel(B, T + 6.)?.1, [B as i64]);
    e.handle_edit(msg(1, B, "改过的句子", true), true, T + 7.)?;
    for id in [key, B as i64] {
        let body = history(&db, id)?;
        assert!(body.contains("改过的句子") && !body.contains("别的服的事"));
    }
    e.reset_linked(B)?;
    assert!(history(&db, B as i64)?.is_empty());
    let remaining = history(&db, key)?;
    assert!(!remaining.contains("改过的句子") && remaining.contains("主服的事"));
    assert_eq!(e.link_channels(A, B, T + 9.)?, key);
    assert!(
        !say(&mut e, 3, B, "重新连通", T + 10.)?
            .to_string()
            .contains("改过的句子")
    );
    Ok(())
}

/// 发完这一轮，返回发出去的文字和加的表情。
fn delivered(e: &mut Engine<'_>, mut out: Outbox) -> rusqlite::Result<Vec<String>> {
    let mut all = Vec::new();
    while let Some(item) = e.next_send(&mut out)? {
        match item {
            Outgoing::Text { text, .. } => all.push(text),
            Outgoing::React { message_id, emoji } => all.push(format!("{message_id}{emoji}")),
            _ => {}
        }
        e.acknowledge(&mut out, true)?;
    }
    Ok(all)
}
fn sending(step: Step<'_>) -> Outbox {
    let Step::Send(out) = step else {
        panic!("回复不见了")
    };
    out
}

/// 和同一个频道一样：另一边改了、删了旧消息，这边正在进行的回复照常发出，也不多问一次模型。
#[test]
fn old_messages_changing_in_a_linked_channel_never_drop_a_reply() -> Test {
    for (edit, typing) in [(true, false), (true, true), (false, false), (false, true)] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, "周六去爬山吗", T)?;
        e.handle_message(msg(2, A, "中午吃什么", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        assert!(json!(r.payload()).to_string().contains("周六去爬山吗"));
        let change = |e: &mut Engine<'_>| {
            if edit {
                e.handle_edit(msg(1, B, "周日去爬山吗", true), true, T + 3.)
            } else {
                e.handle_delete(B, &[1])
            }
        };
        if !typing {
            change(&mut e)?;
        }
        let out = sending(e.finish(r, Ok(reply("吃面吧")), T + 4.)?);
        if typing {
            change(&mut e)?;
        }
        assert_eq!(delivered(&mut e, out)?, ["吃面吧"], "{edit} {typing}");
        assert_eq!(db.day_stats("2026-10-07", None, None)?.calls, 2);
        let stored = history(&db, key)?;
        assert!(!stored.contains("周六去爬山吗") && stored.contains("吃面吧"));
        assert_eq!(stored.contains("周日去爬山吗"), edit);
    }
    Ok(())
}

/// 改了字的照常回答，哪怕提到了它。删掉的才不再说出去。
#[test]
fn a_reply_only_leaves_out_what_was_deleted_in_the_linked_channel() -> Test {
    const SAID: &str = "我家在南京路八号";
    let both = || Completion {
        content: json!({"actions":[{"type":"reply","messages":
            [format!("小红说{SAID}"), "别的没聊什么"]}]})
        .to_string(),
        ..Default::default()
    };
    for (edit, expected) in [
        (true, vec!["小红说我家在南京路八号", "别的没聊什么"]),
        (false, vec!["别的没聊什么"]),
    ] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, SAID, T)?;
        e.handle_message(msg(2, A, "他们在聊什么", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        let out = sending(e.finish(r, Ok(both()), T + 3.)?);
        if edit {
            e.handle_edit(msg(1, B, "我家在北京路八号", true), true, T + 4.)?;
        } else {
            e.handle_delete(B, &[1])?;
        }
        assert_eq!(delivered(&mut e, out)?, expected);
        assert_eq!(history(&db, key)?.contains(SAID), edit);
    }
    Ok(())
}

#[test]
fn a_deleted_remote_message_is_asked_about_again_or_flagged_but_never_ignored() -> Test {
    const SAID: &str = "我家在南京路八号";
    for typing in [false, true] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, SAID, T)?;
        e.handle_message(msg(2, A, "他们在聊什么", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        let answer = Ok(reply("小红说我家在南京路八号"));
        if typing {
            // 只有这一段，不能发了，就在叫它的消息上加个记号。
            let out = sending(e.finish(r, answer, T + 3.)?);
            e.handle_delete(B, &[1])?;
            assert_eq!(delivered(&mut e, out)?, ["2⚠️"]);
        } else {
            e.handle_delete(B, &[1])?;
            assert!(matches!(e.finish(r, answer, T + 3.)?, Step::Idle));
            let again = request(e.start(A, &info(), T + 4.)?);
            assert!(!json!(again.payload()).to_string().contains(SAID));
            let out = sending(e.finish(again, Ok(reply("他删掉了")), T + 5.)?);
            assert_eq!(delivered(&mut e, out)?, ["他删掉了"]);
        }
        assert!(!history(&db, key)?.contains(SAID));
    }
    Ok(())
}

/// 回复里提到过的那句后来删了：同一个人到别的频道叫它时，不再把那段回复带过去。
#[test]
fn a_reply_quoting_a_message_deleted_later_does_not_travel_to_other_channels() -> Test {
    const SAID: &str = "我家在南京路八号";
    for deleted in [false, true] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        e.settings
            .set(Scope::Guild(1), "share_memory", &json!(true))?;
        e.link_channels(A, B, T)?;
        say(&mut e, 1, B, SAID, T)?;
        e.handle_message(msg(2, A, "他们在聊什么", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        let out = sending(e.finish(r, Ok(reply("小红说我家在南京路八号")), T + 3.)?);
        assert_eq!(delivered(&mut e, out)?.len(), 1);
        if deleted {
            e.handle_delete(B, &[1])?;
        }
        let same = IncomingMessage {
            author_id: A + 11,
            ..msg(3, C, "在吗", true)
        };
        e.handle_message(same, T + 10.)?;
        let r = request(e.start(C, &info(), T + 10.)?);
        assert_eq!(json!(r.payload()).to_string().contains(SAID), !deleted);
    }
    Ok(())
}

/// 发错频道，删了重发到这边：这边的回答提到同样的话是应该的。
#[test]
fn moving_a_question_to_the_other_linked_channel_still_gets_an_answer() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.link_channels(A, B, T)?;
    say(&mut e, 1, B, "今晚八点开黑有人吗", T)?;
    e.handle_message(msg(2, A, "今晚八点开黑有人吗", true), T + 2.)?;
    let r = request(e.start(A, &info(), T + 2.)?);
    e.handle_delete(B, &[1])?;
    let out = sending(e.finish(r, Ok(reply("今晚八点开黑，算我一个")), T + 3.)?);
    assert_eq!(delivered(&mut e, out)?, ["今晚八点开黑，算我一个"]);
    Ok(())
}

#[test]
fn check_b404_indirect_recall_after_withdrawal() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    e.link_channels(A, B, T)?;
    say(&mut e, 1, B, CITED, T)?;
    e.handle_message(msg(2, A, "他说什么", true), T + 2.)?;
    let r = request(e.start(A, &info(), T + 2.)?);
    assert!(json!(r.payload()).to_string().contains(CITED));
    let out = sending(e.finish(r, Ok(reply(CITED)), T + 3.)?);
    assert_eq!(delivered(&mut e, out)?, [CITED]);
    e.handle_message(msg(3, C, "刚才闲聊里说什么", true), T + 5.)?;
    let r = request(e.start(C, &info(), T + 5.)?);
    assert!(!json!(r.payload()).to_string().contains(CITED));
    let lookup = Completion {
        content: json!({"actions":[{"type":"recall","channel":"闲聊"}]}).to_string(),
        ..Default::default()
    };
    let r = request(e.finish(r, Ok(lookup), T + 6.)?);
    assert!(
        json!(r.payload()).to_string().contains(CITED),
        "没有读到 A 的回复"
    );
    e.handle_delete(B, &[1])?;
    if let Step::Send(out) = e.finish(r, Ok(reply(CITED)), T + 7.)? {
        let posted = delivered(&mut e, out)?;
        assert!(
            !posted.iter().any(|s| s.contains(CITED)),
            "C 取出了 {posted:?}"
        );
    }
    Ok(())
}

#[test]
fn recall_after_unlink_and_restart_keeps_only_independent_replies() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    e.link_channels(A, B, T)?;
    say(&mut e, 1, B, CITED, T)?;
    e.handle_message(msg(2, A, "刚才说什么", true), T + 2.)?;
    let r = request(e.start(A, &info(), T + 2.)?);
    let both = Completion {
        content: json!({"actions":[{"type":"reply","messages":[CITED,OTHER]}]}).to_string(),
        ..Default::default()
    };
    let out = sending(e.finish(r, Ok(both.clone()), T + 3.)?);
    assert_eq!(delivered(&mut e, out)?, [CITED, OTHER]);
    e.unlink_channel(B, T + 4.)?;
    drop(e);
    let mut e = world(&db, &cfg)?;
    e.handle_message(msg(3, C, "帮忙翻记录", true), T + 5.)?;
    let r = request(e.start(C, &info(), T + 5.)?);
    let lookup = Completion {
        content: json!({"actions":[{"type":"recall","channel":"闲聊"}]}).to_string(),
        ..Default::default()
    };
    let r = request(e.finish(r, Ok(lookup), T + 6.)?);
    assert!(json!(r.payload()).to_string().contains(CITED));
    let out = sending(e.finish(r, Ok(both), T + 7.)?);
    e.handle_delete(B, &[1, 999])?;
    assert_eq!(delivered(&mut e, out)?, [OTHER]);
    for id in [A, C] {
        let saved = history(&db, id as i64)?;
        assert!(saved.contains(OTHER) && !saved.contains(CITED), "{saved}");
    }
    assert_eq!(history(&db, C as i64)?.matches(OTHER).count(), 2);
    Ok(())
}

#[test]
fn check_b404_unrelated_common_word_survives_deletion() -> Test {
    for (source, answer) in [
        (
            "Please bring milk with your groceries.",
            "A rainbow appears with sunlight and rain.",
        ),
        ("Morning market", "The marketing team is busy this morning."),
        ("art", "Rainbows start with sunlight."),
    ] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        e.link_channels(A, B, T)?;
        say(&mut e, 1, B, source, T)?;
        e.handle_message(msg(2, A, "What is a rainbow?", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        let out = sending(e.finish(r, Ok(reply(answer)), T + 3.)?);
        e.handle_delete(B, &[1])?;
        assert_eq!(delivered(&mut e, out)?, [answer]);
    }
    Ok(())
}

#[test]
fn english_quotes_still_track_short_and_partial_phrases() -> Test {
    check_quote_withdrawal("Your pickup code is 840195.", "What is my code?", "840195")?;
    check_quote_withdrawal("Lavender", "What color?", "It was LAVENDER.")?;
    check_quote_withdrawal(
        "Meet me near the garden gate tonight.",
        "Where?",
        "By the garden gate.",
    )?;
    check_quote_withdrawal(
        "今天开会的口令是蓝色星球",
        "What?",
        "他说 blue 也就是蓝色星球",
    )
}

#[test]
fn check_b404_unsent_local_reply_does_not_reappear_in_history() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.handle_message(msg(1, A, "我的行程改到周三", true), T)?;
    let r = request(e.start(A, &info(), T)?);
    let out = sending(e.finish(r, Ok(reply("我记得你行程改到周三")), T + 1.)?);
    e.handle_delete(A, &[1])?;
    assert!(delivered(&mut e, out)?.is_empty());
    e.handle_message(msg(2, A, "在吗", true), T + 2.)?;
    let next = request(e.start(A, &info(), T + 2.)?);
    assert!(
        !json!(next.payload())
            .to_string()
            .contains("我记得你行程改到周三"),
        "模型看到未发送的回复"
    );
    Ok(())
}

/// 另一边删掉一条不相干的旧消息：这边要说的、要办的照常，不多问一次模型，自己说过的话也留在记录里。
#[test]
fn deleting_an_unrelated_remote_message_changes_nothing_here() -> Test {
    // 短消息、谁都会说的话、只是碰巧有几个字一样，都不算提到了它。
    for (remote, answer) in [
        ("好", "八点在地铁口集合，好找的"),
        ("可以", "带把伞就行，可以少带点东西"),
        ("？", "附近有家面馆，要不要试试？"),
        ("😂", "会一点，不是很厉害😂"),
        ("今天晚上吃什么好呢", "今天晚上可以看《盗梦空间》，节奏很紧"),
        ("今天晚上吃什麼好呢", "今天晚上吃什麼都行，别点太辣"),
        ("我也不知道怎么办了", "先画图，再不知道怎么做就列已知条件"),
        ("没什么意思，睡了", "前两小时没什么意思，后面停不下来"),
        ("哈哈哈哈哈哈哈哈哈", "哈哈哈哈哈哈哈哈哈赶紧倒过来晾着"),
        ("good morning everyone", "good morning! barely"),
        ("2026 年的计划写好了", "冬奥会就在 2026 年 2 月，米兰"),
    ] {
        for stage in 0..3 {
            let cfg = AppConfig::default();
            let db = Store::in_memory()?;
            let mut e = world(&db, &cfg)?;
            let key = e.link_channels(A, B, T)?;
            say(&mut e, 1, B, remote, T)?;
            e.handle_message(msg(2, A, "你说呢", true), T + 2.)?;
            let r = request(e.start(A, &info(), T + 2.)?);
            if stage == 0 {
                e.handle_delete(B, &[1])?;
            }
            let both = json!({"actions":[{"type":"reply","messages":[answer]},
                {"type":"remind","text":"关火","minutes":10}]});
            let both = Completion {
                content: both.to_string(),
                ..Default::default()
            };
            let out = sending(e.finish(r, Ok(both), T + 3.)?);
            if stage == 1 {
                e.handle_delete(B, &[1])?;
            }
            assert_eq!(delivered(&mut e, out)?, [answer], "{remote} {stage}");
            e.handle_delete(B, &[1])?;
            assert!(db.reminder(1)?.is_some(), "{remote} {stage}");
            assert!(history(&db, key)?.contains(answer), "{remote} {stage}");
            assert_eq!(db.day_stats("2026-10-07", None, None)?.calls, 2);
        }
    }
    Ok(())
}

/// 等模型的时候那句删了，要办的事却照着它写：不办，拿现在的记录重新问。
#[test]
fn an_order_built_on_a_withdrawn_message_is_asked_again() -> Test {
    for order in [
        json!({"type":"remind","text":"去南京路八号","minutes":10}),
        json!({"type":"remind","text":"出门","say":"该去南京路八号了","minutes":10}),
        json!({"type":"reply","messages":["地址是南京路八号"]}),
    ] {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        let key = e.link_channels(A, B, T)?;
        say(&mut e, 1, B, CITED, T)?;
        e.handle_message(msg(2, A, "十分钟后提醒我去小红家", true), T + 2.)?;
        let r = request(e.start(A, &info(), T + 2.)?);
        e.handle_delete(B, &[1])?;
        let order = Completion {
            content: json!({"actions":[order]}).to_string(),
            ..Default::default()
        };
        assert!(matches!(e.finish(r, Ok(order), T + 3.)?, Step::Idle));
        assert!(db.reminder(1)?.is_none());
        let again = request(e.start(A, &info(), T + 4.)?);
        assert!(!json!(again.payload()).to_string().contains("南京路"));
        assert!(!history(&db, key)?.contains("南京路"));
    }
    Ok(())
}

/// 连通的另一个频道只是换了分类、关了看图：这边正在想的照常用，不重新问。
#[test]
fn moving_the_other_linked_channel_does_not_repeat_this_question() -> Test {
    for change in 0..2 {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = world(&db, &cfg)?;
        e.link_channels(A, B, T)?;
        say(&mut e, 1, B, "周六去爬山", T)?;
        e.handle_message(msg(2, A, "那边约了什么", true), T + 9.)?;
        let r = request(e.start(A, &info(), T + 9.)?);
        if change == 0 {
            let moved = ChannelPlace {
                category_id: Some(77),
                ..place(2, "大厅")
            };
            e.set_place(B, moved, "别的服")?;
        } else {
            e.settings.set(Scope::Guild(2), "vision", &json!(false))?;
            e.refresh_privacy(T + 10.)?;
        }
        let out = sending(e.finish(r, Ok(reply("约了周六去爬山")), T + 11.)?);
        assert_eq!(delivered(&mut e, out)?, ["约了周六去爬山"]);
    }
    Ok(())
}

/// 那边不再给别处看：读过它的回答不要，点名留着重新问。它的消息并没有删，不能当成撤回。
#[test]
fn a_channel_that_stops_sharing_is_not_treated_as_deleted() -> Test {
    let cfg = AppConfig::default();
    let db = Store::in_memory()?;
    let mut e = world(&db, &cfg)?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    say(&mut e, 1, A, "暗号是紫荆花园", T)?;
    e.handle_message(msg(2, C, "闲聊那边说了什么", true), T + 9.)?;
    let r = request(e.start(C, &info(), T + 9.)?);
    let lookup = Completion {
        content: json!({"actions":[{"type":"recall","channel":"闲聊"}]}).to_string(),
        ..Default::default()
    };
    let r = request(e.finish(r, Ok(lookup), T + 10.)?);
    assert!(json!(r.payload()).to_string().contains("紫荆花园"));
    e.settings
        .set(Scope::Channel(A), "share_memory", &json!(false))?;
    e.refresh_privacy(T + 11.)?;
    let step = e.finish(r, Ok(reply("说暗号是紫荆花园")), T + 12.)?;
    assert!(!matches!(step, Step::Send(_)));
    assert!(!history(&db, C as i64)?.contains("紫荆花园"));
    assert!(history(&db, A as i64)?.contains("紫荆花园"));
    let r = request(e.start(C, &info(), T + 13.)?);
    assert!(!json!(r.payload()).to_string().contains("紫荆花园"));
    Ok(())
}
