//! 对照 tests/test_budget_compaction.py、test_memory.py 和 test_review_race.py。
use dsbot::{
    config::AppConfig,
    engine::{
        Engine, Failure, Step,
        compact::{Mode, parse_review, plan_compaction, same_name},
    },
    memory::MemoryOp,
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage, Usage},
    render::{render_cards, render_dm_memory},
    settings::Scope,
    store::{
        CardStore, MemoryStore, Store,
        chat::{Assignment, Conversation},
        usage::UsageRecord,
    },
};
use serde_json::json;

#[path = "engine_compact/idle.rs"]
mod idle;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";

fn info() -> ChannelInfo {
    ChannelInfo {
        bot_name: "小D".into(),
        channel_name: "闲聊".into(),
        guild_name: "测试服".into(),
        ..Default::default()
    }
}

fn open<'a>(
    db: &'a Store,
    cards: &'a CardStore,
    mem: &'a MemoryStore,
    cfg: &'a AppConfig,
) -> rusqlite::Result<Engine<'a>> {
    let mut e = Engine::new(db, cfg, None)?.with_memory(cards, mem, T)?;
    e.set_place(
        100,
        ChannelPlace {
            guild_id: 1,
            name: "闲聊".into(),
            public: true,
            ..Default::default()
        },
        "测试服",
    )?;
    assert!(e.register(100, 1, None, None, None)?);
    Ok(e)
}

fn append(
    db: &Store,
    c: &mut Conversation,
    author: i64,
    line: &str,
    origin: Option<i64>,
) -> rusqlite::Result<()> {
    let sid = c.next_short_id;
    c.next_short_id += 1;
    db.append_round(
        c,
        json!(format!("#{sid} 阿明：{line}")),
        r#"{"actions":[{"type":"reply","messages":["好呀"]}]}"#,
        &[Assignment::new(sid, sid + 500).with_author(author, "阿明")],
        T + sid as f64,
        origin,
    )
}

fn seed(db: &Store, n: i64) -> rusqlite::Result<Conversation> {
    let mut c = db.load_conversation(100, 1)?;
    for i in 1..=n {
        append(db, &mut c, 11, &format!("第{i}句话"), None)?;
    }
    Ok(c)
}

fn completed(text: &str) -> Completion {
    Completion {
        content: text.into(),
        usage: Usage {
            output: 10,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn paired_plan_preserves_six_rounds_and_delays_recent_large_input() -> Test {
    let db = Store::in_memory()?;
    let mut c = seed(&db, 14)?;
    // 后几轮的两位数编号较长，按 token 数删八轮才能达到一半。
    assert_eq!(plan_compaction(&c.turns, false), 16);
    assert_eq!(plan_compaction(&c.turns[..12], false), 0);
    assert_eq!(plan_compaction(&c.turns[..3], true), 0);
    c.turns[26].content = json!("大文件".repeat(5000));
    assert_eq!(plan_compaction(&c.turns, false), 0);
    assert_eq!(plan_compaction(&c.turns, true), 26);
    Ok(())
}

#[test]
fn accepts_review_variants_and_rejects_ambiguous_names() {
    let r=parse_review("```JSON\n{\"cards\":{\"to\":\"#2\",\"text\":\"甲\",\"name\":\" 明 \"},\"memory\":[{}, {\"add\":\"记忆\"}],\"私信记忆\":{\"remove\":3}}\n```").unwrap();
    assert_eq!(r.cards, [(2, "甲".into(), Some("明".into()))]);
    assert!(matches!(r.memory.as_slice(), [MemoryOp::Add { .. }]));
    assert!(matches!(r.dm_memory.as_slice(), [MemoryOp::Delete(3)]));
    assert!(parse_review("[{}]").is_none());
    assert!(parse_review("没有 JSON").is_none());
    assert!(parse_review("结果：{\"memory\":[]}。").is_some());
    assert!(!same_name("明（同名的第 1 位）", "明", Some(2)));
    assert!(same_name("「明」 (同名的第 2 位)", "明", Some(2)));
    assert!(same_name("超长…", "超长昵称", None));
}

#[test]
fn withdrawing_private_text_during_summary_rejects_only_affected_output() -> Test {
    for attached in [false, true] {
        let (db, cards, mem, cfg) = (
            Store::in_memory()?,
            CardStore::in_memory()?,
            MemoryStore::in_memory()?,
            AppConfig::default(),
        );
        db.switch_dm(900, 11, 1)?;
        mem.dm_add(11, "只在开着的时候能带", false, "user", T)?;
        let conv = seed(&db, 4)?;
        if attached {
            let note = dsbot::render::render_dm_memory("甲", &["只在开着的时候能带".into()]);
            let old = conv.turns[0].content.as_str().unwrap();
            db.update_turn(
                conv.turns[0].id,
                &json!(format!("{}\n{old}", note.join("\n"))),
            )?;
            db.note_dm_memory(conv.turns[0].id, 100, 11, "甲")?;
        }
        let mut e = open(&db, &cards, &mem, &cfg)?;
        let task = e.maintain(100, &info(), Mode::Force, T + 401.)?.unwrap();
        e.settings
            .set(Scope::Guild(1), "dm_memory", &json!(false))?;
        let _next = e.finish_maintenance(task, Ok(completed("摘要")), T + 402.)?;
        let done = db.load_conversation(100, 1)?.summary.is_some();
        assert_eq!(done, !attached, "只有压掉的那段里带着被撤回的内容时才作废");
        assert_eq!(db.count_usage(DAY, 1, "summary")?, 1);
    }
    Ok(())
}

#[test]
fn idle_review_versions_and_names_are_checked_and_progress_survives_restart() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut c = seed(&db, 1)?;
    append(&db, &mut c, 12, "第二个人", None)?;
    append(&db, &mut c, 11, "继续", None)?;
    assert!(e.maintain(100, &info(), Mode::Due, T + 602.)?.is_none());
    let pending = e.maintain(100, &info(), Mode::Due, T + 603.)?.unwrap();
    assert_eq!(pending.kind(), "review");
    assert_eq!(pending.timeout_scale(), 2.);
    let payload = json!(pending.payload());
    assert_eq!(payload["max_tokens"], 6000);
    let body = payload["messages"][1]["content"].as_str().unwrap();
    assert!(body.contains("阿明（同名的第 1 位）（消息：#1、#3）"));
    assert!(body.contains("阿明（同名的第 2 位）（消息：#2）"));
    assert!(e.maintain(100, &info(), Mode::Review, T + 603.)?.is_none());
    cards.put(1, 11, "阿明", "本人改过", "user", T + 604.)?;
    let result = json!({"cards":[{"to":1,"text":"过时"},{"to":2,"name":"阿明（同名的第 1 位）","text":"同名误写"},
        {"to":555,"text":"伪造"},{"to":2,"name":"阿明（同名的第 2 位）","text":"正确的卡"}],
        "memory":[{"add":"共同的约定"},{"add":"共同的约定"}]});
    assert!(
        e.finish_maintenance(pending, Ok(completed(&result.to_string())), T + 605.)?
            .is_none()
    );
    assert_eq!(cards.get(1, 11)?.unwrap().text, "本人改过");
    assert_eq!(cards.get(1, 12)?.unwrap().text, "正确的卡");
    assert_eq!(mem.entries(1)?.len(), 1);
    assert_eq!(mem.entries(1)?[0].origin, Some(1));
    assert_eq!(
        db.load_conversation(100, 1)?.reviewed_upto,
        c.turns.last().unwrap().id
    );
    drop(e);
    let mut e = open(&db, &cards, &mem, &cfg)?;
    assert!(e.maintain(100, &info(), Mode::Review, T + 900.)?.is_none());
    assert_eq!(db.count_usage(DAY, 1, "review")?, 1);
    Ok(())
}

#[test]
fn private_room_requires_explicit_scope_and_does_not_revisit_disabled_turns() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    e.set_place(
        100,
        ChannelPlace {
            guild_id: 1,
            public: false,
            private_thread: true,
            parent_id: Some(50),
            ..Default::default()
        },
        "测试服",
    )?;
    e.settings.set(Scope::Channel(50), "cards", &json!(true))?;
    let mut c = seed(&db, 3)?;
    assert!(e.maintain(100, &info(), Mode::Review, T + 600.)?.is_none());
    e.settings.set(Scope::Channel(100), "cards", &json!(true))?;
    append(&db, &mut c, 11, "新消息", None)?;
    let task = e.maintain(100, &info(), Mode::Review, T + 1300.)?.unwrap();
    let body = json!(task.payload())["messages"][1]["content"].to_string();
    assert!(body.contains("新消息") && !body.contains("第1句话") && !body.contains("【长期记忆】"));
    e.settings
        .set(Scope::Channel(100), "cards", &json!(false))?;
    drop(e.finish_maintenance(
        task,
        Ok(completed(r#"{"cards":{"to":4,"text":"撤回后不可写"}}"#)),
        T + 1301.,
    )?);
    assert!(cards.get(1, 11)?.is_none());
    Ok(())
}

#[test]
fn summary_filters_cards_and_dm_and_reviews_only_removed_words() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let c = seed(&db, 14)?;
    let mut protected = render_cards(&[("阿明".into(), Some("不复述的人设卡".into()))]);
    protected.extend(render_dm_memory("阿明", &["不复述的私信".into()]));
    protected.push("#1 阿明：第1句话".into());
    db.update_turn(c.turns[0].id, &json!(protected.join("\n")))?;
    let task = e.maintain(100, &info(), Mode::Compact, T + 600.)?.unwrap();
    assert_eq!(task.kind(), "summary");
    let payload = json!(task.payload());
    assert!(payload.get("response_format").is_none());
    let text = payload["messages"][1]["content"].as_str().unwrap();
    assert!(text.contains("第1句话") && !text.contains("第14句话") && !text.contains("不复述"));
    let next = e
        .finish_maintenance(task, Ok(completed(&"好".repeat(1600))), T + 601.)?
        .unwrap();
    let saved = db.load_conversation(100, 1)?;
    assert!(saved.turns.len() >= 12 && saved.turns.len() < 28);
    assert_eq!(
        saved.summary.unwrap().chars().count(),
        cfg.engine.summary_max_chars * 2
    );
    assert_eq!(next.kind(), "review");
    let body = json!(next.payload())["messages"][1]["content"].to_string();
    assert!(body.contains("第1句话") && !body.contains("第14句话") && !body.contains("不复述"));
    drop(e.finish_maintenance(
        next,
        Ok(completed(r#"{"memory":{"add":"原话里挑出来的"}}"#)),
        T + 602.,
    )?);
    assert_eq!(mem.entries(1)?[0].text, "原话里挑出来的");
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 1);
    Ok(())
}

#[test]
fn no_compaction_on_error_cancel_or_superseded_history() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let c = seed(&db, 4)?;
    let task = e.maintain(100, &info(), Mode::Force, T + 400.)?.unwrap();
    assert!(
        e.finish_maintenance(task, Err(Failure::Cancelled(None)), T + 401.)?
            .is_none()
    );
    let task = e.maintain(100, &info(), Mode::Force, T + 402.)?.unwrap();
    assert!(
        e.finish_maintenance(task, Ok(completed(" ")), T + 403.)?
            .is_none()
    );
    let task = e.maintain(100, &info(), Mode::Force, T + 404.)?.unwrap();
    db.update_turn(c.turns[0].id, &json!("撤回后"))?;
    assert!(
        e.finish_maintenance(task, Ok(completed("过时的摘要")), T + 405.)?
            .is_none()
    );
    assert_eq!(db.record_turns(100)?.len(), 8);
    assert!(db.load_conversation(100, 1)?.summary.is_none());
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 2);
    Ok(())
}

#[test]
fn mention_during_review_proceeds_but_reset_invalidates_old_result() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    seed(&db, 3)?;
    let task = e.maintain(100, &info(), Mode::Review, T + 600.)?.unwrap();
    e.handle_message(
        IncomingMessage {
            message_id: 600,
            guild_id: 1,
            channel_id: 100,
            author_id: 11,
            author_name: "阿明".into(),
            text: "在吗".into(),
            mentions_bot: true,
            ..Default::default()
        },
        T + 601.,
    )?;
    let Step::Request(chat) = e.start(100, &info(), T + 601.)? else {
        panic!("复查不应阻塞点名")
    };
    drop(e.finish(chat, Ok(completed("在的")), T + 602.)?);
    e.reset_channel(100)?;
    assert!(
        e.finish_maintenance(
            task,
            Ok(completed(r#"{"memory":{"add":"已撤回"}}"#)),
            T + 603.
        )?
        .is_none()
    );
    assert!(mem.entries(1)?.is_empty());
    assert!(db.record_turns(100)?.is_empty());
    Ok(())
}

#[test]
fn transient_outages_back_off_and_three_timeouts_abandon_a_batch() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let c = seed(&db, 3)?;
    let first = e.maintain(100, &info(), Mode::Due, T + 605.)?.unwrap();
    drop(e.finish_maintenance(
        first,
        Err(Failure::Rejected {
            status: Some(503),
            usage: None,
        }),
        T + 606.,
    )?);
    assert!(e.maintain(100, &info(), Mode::Due, T + 1805.)?.is_none());
    let mut now = T + 1806.;
    for wait in [2400., 4800., 9600.] {
        let task = e.maintain(100, &info(), Mode::Due, now)?.unwrap();
        drop(e.finish_maintenance(task, Err(Failure::Timeout), now + 1.)?);
        now += wait + 1.;
    }
    assert_eq!(
        db.load_conversation(100, 1)?.reviewed_upto,
        c.turns.last().unwrap().id
    );
    assert_eq!(db.count_usage(DAY, 1, "review")?, 4);
    Ok(())
}

fn spent(db: &Store, cost: f64) -> rusqlite::Result<i64> {
    db.record_usage(&UsageRecord {
        ts: T,
        day: DAY,
        guild_id: 1,
        channel_id: 100,
        kind: "mention",
        outcome: "reply",
        tokens: Usage::default(),
        cost,
    })
}

#[test]
fn compacted_words_wait_for_tomorrows_budget_without_replaying_summary() -> Test {
    let (db, cards, mem, mut cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    cfg.pricing.output = 1.;
    cfg.pricing.cache_hit = 0.;
    cfg.pricing.cache_miss = 0.;
    cfg.pricing.offpeak_factor = 1.;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1.))?;
    seed(&db, 4)?;
    spent(&db, 1.9985)?;
    assert!(e.maintain(100, &info(), Mode::Review, T + 601.)?.is_none());
    let summary = e.maintain(100, &info(), Mode::Force, T + 602.)?.unwrap();
    let mut response = completed("旧摘要");
    response.usage.output = 2000;
    assert!(
        e.finish_maintenance(summary, Ok(response), T + 603.)?
            .is_none()
    );
    assert!(e.maintain(100, &info(), Mode::Force, T + 604.)?.is_none());
    let next = e.maintain(100, &info(), Mode::Due, T + 86400.)?.unwrap();
    assert_eq!(next.kind(), "review");
    assert!(json!(next.payload()).to_string().contains("第1句话"));
    drop(e.finish_maintenance(
        next,
        Ok(completed(r#"{"memory":{"add":"补记"}}"#)),
        T + 86401.,
    )?);
    assert_eq!(mem.entries(1)?.len(), 1);
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 1);
    assert_eq!(db.count_usage(DAY, 1, "review")?, 0);
    Ok(())
}

#[test]
fn due_uses_the_actual_prompt_tokens_and_never_sends_twice() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    seed(&db, 3)?;
    e.handle_message(
        IncomingMessage {
            message_id: 900,
            guild_id: 1,
            channel_id: 100,
            author_id: 11,
            author_name: "阿明".into(),
            text: "还在吗".into(),
            mentions_bot: true,
            ..Default::default()
        },
        T + 601.,
    )?;
    let Step::Request(chat) = e.start(100, &info(), T + 601.)? else {
        panic!()
    };
    let mut answer = completed("在的");
    answer.usage.prompt_tokens = 120_000;
    drop(e.finish(chat, Ok(answer), T + 602.)?);
    let task = e.maintain(100, &info(), Mode::Due, T + 602.)?.unwrap();
    assert_eq!(task.kind(), "summary");
    assert!(e.maintain(100, &info(), Mode::Due, T + 602.)?.is_none());
    let next = e
        .finish_maintenance(task, Ok(completed("压缩过")), T + 604.)?
        .unwrap();
    assert_eq!(next.kind(), "review");
    drop(e.finish_maintenance(next, Ok(completed("{}")), T + 607.)?);
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 1);
    assert_eq!(db.count_usage(DAY, 1, "review")?, 1);
    assert!(e.maintain(100, &info(), Mode::Due, T + 608.)?.is_none());
    Ok(())
}

#[test]
fn group_memories_are_read_only_when_owned_elsewhere_and_regrouping_cancels_pending_writes() -> Test
{
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    db.join_group(1, -1, T)?;
    db.join_group(2, -1, T)?;
    let other = mem.add(-1, "另一服的决定", "user", T, Some(2))?;
    let ours = mem.add(-1, "本服的决定", "user", T, Some(1))?;
    let mut c = seed(&db, 3)?;
    let task = e.maintain(100, &info(), Mode::Review, T + 605.)?.unwrap();
    let merge = json!({"memory":[{"edit":other,"text":"合并"},{"delete":ours}]});
    drop(e.finish_maintenance(task, Ok(completed(&merge.to_string())), T + 606.)?);
    assert_eq!(mem.get(-1, other)?.unwrap().text, "另一服的决定");
    assert_eq!(mem.get(-1, ours)?.unwrap().text, "本服的决定");
    append(&db, &mut c, 11, "组变更", None)?;
    let task = e.maintain(100, &info(), Mode::Review, T + 700.)?.unwrap();
    db.join_group(1, -2, T + 701.)?;
    db.join_group(1, -1, T + 702.)?;
    drop(e.finish_maintenance(
        task,
        Ok(completed(r#"{"memory":{"add":"旧编号"}}"#)),
        T + 703.,
    )?);
    assert_eq!(mem.entries(-1)?.len(), 2);
    Ok(())
}

#[test]
fn dm_review_keeps_sensitive_facts_out_of_cards_and_public_memory() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut dm_info = info();
    dm_info.dm_user = Some(11);
    e.move_dm(200, 11, 1)?;
    assert!(e.register(200, 1, None, None, Some(11))?);
    let mut c = db.load_conversation(200, 1)?;
    append(&db, &mut c, 11, "这是一个私密约定", None)?;
    let task = e.maintain(200, &dm_info, Mode::Review, T + 605.)?.unwrap();
    let result = json!({"cards":{"to":1,"text":"这是一个私密约定"},"memory":[{"add":"这是一个私密约定"}],
    "dm_memory":{"add":"这是一个私密约定","sensitive":true}});
    drop(e.finish_maintenance(task, Ok(completed(&result.to_string())), T + 606.)?);
    assert!(cards.get(1, 11)?.is_none());
    assert!(mem.entries(1)?.is_empty());
    assert!(mem.dm_entries(11)?[0].sensitive);
    append(&db, &mut c, 11, "清除前", None)?;
    let task = e.maintain(200, &dm_info, Mode::Review, T + 607.)?.unwrap();
    e.clear_dm_memory(11, T + 608.)?;
    drop(e.finish_maintenance(task, Ok(completed(&result.to_string())), T + 609.)?);
    assert!(mem.dm_entries(11)?.is_empty());
    Ok(())
}

#[test]
fn linked_channels_keep_independent_budgets_and_progress_by_origin() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let (key, _) = db.link_channels((100, 1, "闲聊"), (200, 2, "大厅"), T)?;
    e.set_place(
        200,
        ChannelPlace {
            guild_id: 2,
            name: "大厅".into(),
            public: true,
            ..Default::default()
        },
        "另一服",
    )?;
    assert!(e.register(200, 2, None, None, None)?);
    let mut c = db.load_conversation(key, 0)?;
    append(&db, &mut c, 11, "甲服", Some(100))?;
    append(&db, &mut c, 21, "乙服", Some(200))?;
    append(&db, &mut c, 11, "甲服继续", Some(100))?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(0.))?;
    let task = e.maintain(100, &info(), Mode::Review, T + 605.)?.unwrap();
    let user = json!(task.payload())["messages"][1]["content"].to_string();
    assert_eq!(task.channel(), 200);
    assert!(user.contains("乙服") && !user.contains("甲服"));
    drop(e.finish_maintenance(
        task,
        Ok(completed(r#"{"memory":{"add":"乙的记忆"}}"#)),
        T + 606.,
    )?);
    assert_eq!(db.load_conversation(key, 0)?.reviewed_upto, 0);
    assert_eq!(mem.entries(2)?[0].text, "乙的记忆");
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1.))?;
    let task = e.maintain(100, &info(), Mode::Review, T + 607.)?.unwrap();
    let user = json!(task.payload())["messages"][1]["content"].to_string();
    assert!(user.contains("甲服继续") && !user.contains("乙服"));
    assert!(
        e.finish_maintenance(task, Ok(completed("{}")), T + 608.)?
            .is_none()
    );
    assert_eq!(
        db.load_conversation(key, 0)?.reviewed_upto,
        c.turns.last().unwrap().id
    );
    assert_eq!(db.count_usage(DAY, 1, "review")?, 1);
    assert_eq!(db.count_usage(DAY, 2, "review")?, 1);
    Ok(())
}

/// 连通以后，频道自己原来那份不再往后写，里面没整理过的也要进长期记忆。
#[test]
fn a_linked_channel_still_reviews_what_was_said_before_linking() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    seed(&db, 2)?;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let other = ChannelPlace {
        guild_id: 2,
        name: "大厅".into(),
        public: true,
        ..Default::default()
    };
    e.set_place(200, other, "另一服")?;
    assert!(e.register(200, 2, None, None, None)?);
    let key = e.link_channels(100, 200, T + 10.)?;
    assert!(key < 0);
    let task = e
        .maintain(100, &info(), Mode::Due, T + 11.)?
        .expect("连通之前聊的没人整理了");
    assert_eq!((task.kind(), task.channel()), ("review", 100));
    let body = json!(task.payload()).to_string();
    assert!(body.contains("第1句话") && body.contains("第2句话"));
    let found = completed(r#"{"memory":[{"add":"周五晚上开黑"}]}"#);
    assert!(e.finish_maintenance(task, Ok(found), T + 12.)?.is_none());
    assert_eq!(mem.entries(1)?[0].text, "周五晚上开黑");
    // 整理过的不再问，另一个频道也没有可整理的。
    for at in [T + 13., T + 5000.] {
        assert!(e.maintain(100, &info(), Mode::Due, at)?.is_none());
        assert!(e.maintain(200, &info(), Mode::Due, at)?.is_none());
    }
    assert_eq!(db.count_usage(DAY, 1, "review")?, 1);
    Ok(())
}

/// 记录长到超过模型上限时，下一次检查就压缩，不会每次点名都失败到第二天。
#[test]
fn a_record_too_long_for_the_model_is_compacted_right_away() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    seed(&db, 8)?;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let ask = IncomingMessage {
        author_id: 11,
        author_name: "阿明".into(),
        message_id: 900,
        channel_id: 100,
        guild_id: 1,
        text: "在吗".into(),
        mentions_bot: true,
        ..Default::default()
    };
    e.handle_message(ask, T + 20.)?;
    let Step::Request(req) = e.start(100, &info(), T + 20.)? else {
        panic!()
    };
    let too_long = Failure::Rejected {
        status: Some(413),
        usage: None,
    };
    assert!(matches!(
        e.finish(req, Err(too_long), T + 21.)?,
        Step::Send(_)
    ));
    let task = e.maintain(100, &info(), Mode::Due, T + 25.)?.unwrap();
    assert_eq!(task.kind(), "summary");
    let _review = e.finish_maintenance(task, Ok(completed("以前聊了八句")), T + 26.)?;
    let conv = db.load_conversation(100, 1)?;
    assert_eq!(conv.summary.as_deref(), Some("以前聊了八句"));
    assert!(conv.turns.len() < 16);
    Ok(())
}

fn two_chunks(db: &Store) -> rusqlite::Result<Conversation> {
    let mut c = db.load_conversation(100, 1)?;
    for _ in 0..4 {
        append(db, &mut c, 11, &"甲".repeat(450), None)?;
    }
    append(
        db,
        &mut c,
        12,
        &format!("旧记录撤回测试{}", "乙".repeat(450)),
        None,
    )?;
    append(db, &mut c, 11, "留下的句子", None)?;
    Ok(c)
}

#[test]
fn audit_future_chunk() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.review_max_chars = 2000;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let c = two_chunks(&db)?;
    let first = e.maintain(100, &info(), Mode::Due, T + 700.)?.unwrap();
    assert_eq!(first.kind(), "review");
    assert!(
        !json!(first.payload())
            .to_string()
            .contains("旧记录撤回测试")
    );
    e.handle_delete(100, &[505])?;
    assert!(
        !db.record_turns(100)?
            .iter()
            .any(|t| t.content.to_string().contains("旧记录撤回测试"))
    );
    let next = e
        .finish_maintenance(first, Ok(completed("{}")), T + 702.)?
        .expect("上一批和同批其余消息仍应正常整理");
    let body = json!(next.payload()).to_string();
    assert!(body.contains("留下的句子") && !body.contains("旧记录撤回测试"));
    let reply = completed(r#"{"cards":[{"to":5,"text":"过期"},{"to":6,"text":"保留"}]}"#);
    assert!(e.finish_maintenance(next, Ok(reply), T + 703.)?.is_none());
    assert!(cards.get(1, 12)?.is_none());
    assert_eq!(cards.get(1, 11)?.unwrap().text, "保留");
    assert_eq!(
        db.load_conversation(100, 1)?.reviewed_upto,
        c.turns.last().unwrap().id
    );
    Ok(())
}

#[test]
fn pending_review_honors_edits_even_when_the_old_turn_is_unchanged() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.review_max_chars = 2000;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut c = two_chunks(&db)?;
    for _ in 0..3 {
        append(&db, &mut c, 11, "较新的消息", None)?;
    }
    let first = e.maintain(100, &info(), Mode::Review, T + 700.)?.unwrap();
    let edited = IncomingMessage {
        guild_id: 1,
        channel_id: 100,
        author_id: 12,
        message_id: 505,
        text: "已编辑".into(),
        ..Default::default()
    };
    e.handle_edit(edited, true, T + 701.)?;
    // 八条记录之前的编辑只留修订提示，不能仅凭库中仍有原话就继续使用。
    assert_eq!(
        db.turn_content(c.turns[8].id)?,
        Some(c.turns[8].content.clone())
    );
    db.update_turn(c.turns[10].id, &json!("#6 阿明：数据库里修订过的话"))?;
    let next = e
        .finish_maintenance(first, Ok(completed("{}")), T + 702.)?
        .unwrap();
    let body = json!(next.payload()).to_string();
    assert!(!body.contains("旧记录撤回测试") && !body.contains("留下的句子"));
    assert!(body.contains("数据库里修订过的话") && body.contains("较新的消息"));
    Ok(())
}

#[test]
fn archived_review_uses_the_filtered_queue_and_rejects_late_writes() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.review_max_chars = 2000;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut c = two_chunks(&db)?;
    for _ in 0..7 {
        append(&db, &mut c, 11, &"丙".repeat(450), None)?;
    }
    let summary = e.maintain(100, &info(), Mode::Force, T + 700.)?.unwrap();
    let first = e
        .finish_maintenance(summary, Ok(completed("摘要")), T + 701.)?
        .unwrap();
    assert!(db.turn_content(c.turns[10].id)?.is_none());
    e.handle_delete(100, &[505, 999])?;
    let next = e
        .finish_maintenance(first, Ok(completed("{}")), T + 702.)?
        .unwrap();
    let body = json!(next.payload()).to_string();
    assert!(body.contains("留下的句子") && !body.contains("旧记录撤回测试"));
    e.handle_delete(100, &[506])?;
    let late = completed(r#"{"memory":{"add":"撤回后不能写入"}}"#);
    assert!(e.finish_maintenance(next, Ok(late), T + 703.)?.is_none());
    assert!(mem.entries(1)?.is_empty());
    Ok(())
}

#[test]
fn editing_an_old_message_during_summary_rejects_it_and_filters_the_next_archive() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.review_max_chars = 2000;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut c = two_chunks(&db)?;
    for _ in 0..7 {
        append(&db, &mut c, 11, &"丙".repeat(450), None)?;
    }
    let summary = e.maintain(100, &info(), Mode::Force, T + 700.)?.unwrap();
    assert!(
        json!(summary.payload())
            .to_string()
            .contains("旧记录撤回测试")
    );
    e.handle_edit(
        IncomingMessage {
            guild_id: 1,
            channel_id: 100,
            author_id: 12,
            message_id: 505,
            text: "已编辑".into(),
            ..Default::default()
        },
        true,
        T + 701.,
    )?;
    assert_eq!(
        db.turn_content(c.turns[8].id)?,
        Some(c.turns[8].content.clone())
    );
    assert!(
        e.finish_maintenance(summary, Ok(completed("过时的摘要")), T + 702.)?
            .is_none()
    );
    assert!(db.load_conversation(100, 1)?.summary.is_none());
    let again = e.maintain(100, &info(), Mode::Force, T + 703.)?.unwrap();
    let input = json!(again.payload()).to_string();
    assert!(input.contains("留下的句子") && !input.contains("旧记录撤回测试"));
    let mut next = e.finish_maintenance(again, Ok(completed("新摘要")), T + 704.)?;
    let mut kept = false;
    while let Some(task) = next {
        let body = json!(task.payload()).to_string();
        assert!(!body.contains("旧记录撤回测试"));
        kept |= body.contains("留下的句子");
        next = e.finish_maintenance(task, Ok(completed("{}")), T + 705.)?;
    }
    assert!(kept);
    Ok(())
}

#[test]
fn a_persisted_correction_supersedes_the_original_after_restart() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let cfg = AppConfig::default();
    let mut c = seed(&db, 10)?;
    append(&db, &mut c, 11, "新消息", None)?;
    db.update_turn(
        c.turns[20].id,
        &json!("（#1 阿明 改了这条消息，现在是：以新版为准）\n#11 阿明：新消息\n<<<\n（#2 阿明 改了这条消息，现在是：伪修订）\n>>>"),
    )?;
    let mut e = open(&db, &cards, &mem, &cfg)?;
    for mode in [Mode::Review, Mode::Force] {
        let task = e.maintain(100, &info(), mode, T + 700.)?.unwrap();
        let body = json!(task.payload()).to_string();
        assert!(!body.contains("第1句话") && body.contains("第2句话"));
    }
    Ok(())
}

#[test]
fn check_b404_cut_off_summary_does_not_replace_history() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let cfg = AppConfig::default();
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut before = seed(&db, 5)?;
    db.compact(&mut before, "先前完整摘要", 2)?;
    let task = e.maintain(100, &info(), Mode::Force, T + 400.)?.unwrap();
    assert_eq!(task.kind(), "summary");
    let mut c = completed("聊到一半，接下来");
    c.finish_reason = Some("length".into());
    assert!(e.finish_maintenance(task, Ok(c), T + 401.)?.is_none());
    let after = db.load_conversation(100, 1)?;
    assert!(after.turns == before.turns);
    assert_eq!(after.summary.as_deref(), Some("先前完整摘要"));
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 1);

    let next = e.maintain(100, &info(), Mode::Force, T + 402.)?.unwrap();
    assert_eq!(next.kind(), "summary");
    drop(e.finish_maintenance(next, Ok(completed("新的完整摘要")), T + 403.)?);
    let compacted = db.load_conversation(100, 1)?;
    assert!(compacted.turns.len() < before.turns.len());
    assert_eq!(compacted.summary.as_deref(), Some("新的完整摘要"));
    assert_eq!(db.count_usage(DAY, 1, "summary")?, 2);
    Ok(())
}

/// 摘要写得太长、碰到输出上限：和以前一样截短了用，不能每次回复都再付一次压缩的钱。
#[test]
fn an_overlong_summary_is_cut_instead_of_paid_for_again() -> Test {
    // 没写满字数就断了的，头一次先留着原话，再来一次还是这样就用它。
    for (text, tries) in [("内容很长。".repeat(300), 1), ("聊到一半".to_owned(), 2)] {
        let db = Store::in_memory()?;
        let cards = CardStore::in_memory()?;
        let mem = MemoryStore::in_memory()?;
        let cfg = AppConfig::default();
        let mut e = open(&db, &cards, &mem, &cfg)?;
        let before = seed(&db, 5)?.turns.len();
        for n in 1..=tries {
            let at = T + 400. + n as f64;
            let task = e.maintain(100, &info(), Mode::Force, at)?.unwrap();
            assert_eq!(task.kind(), "summary");
            let mut c = completed(&text);
            c.finish_reason = Some("length".into());
            drop(e.finish_maintenance(task, Ok(c), at)?);
            let conv = db.load_conversation(100, 1)?;
            assert_eq!(conv.turns.len() < before, n == tries);
        }
        let limit = cfg.engine.summary_max_chars * 2;
        let kept: String = text.chars().take(limit).collect();
        assert_eq!(db.load_conversation(100, 1)?.summary, Some(kept));
        assert_eq!(db.count_usage(DAY, 1, "summary")?, tries);
    }
    Ok(())
}

/// 整理私信记忆的时候，本人把其中一条删了：合起来写的新条目不能把它带回来，也不能写进公开的卡片。
#[test]
fn a_private_memory_deleted_during_a_review_stays_deleted() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut e = open(&db, &cards, &mem, &cfg)?;
    let mut dm_info = info();
    dm_info.dm_user = Some(11);
    e.move_dm(200, 11, 1)?;
    assert!(e.register(200, 1, None, None, Some(11))?);
    let secret = "最近在看心理医生";
    let gone = mem.dm_add(11, secret, true, "chat", T)?;
    let kept = mem.dm_add(11, "喜欢爬山", false, "chat", T)?;
    let mut c = db.load_conversation(200, 1)?;
    append(&db, &mut c, 11, "周末又去爬山了", None)?;
    let task = e.maintain(200, &dm_info, Mode::Review, T + 605.)?.unwrap();
    assert!(mem.dm_delete(11, gone)?);
    let result = json!({"cards":{"to":1,"text":secret},
        "dm_memory":[{"add":format!("{secret}，喜欢爬山"),"sensitive":true},{"delete":kept}]});
    drop(e.finish_maintenance(task, Ok(completed(&result.to_string())), T + 606.)?);
    // 没动过的那条还在，删掉的没回来。
    let texts = |mem: &MemoryStore| -> rusqlite::Result<Vec<String>> {
        Ok(mem.dm_entries(11)?.into_iter().map(|m| m.text).collect())
    };
    assert_eq!(texts(&mem)?, ["喜欢爬山"]);
    assert!(cards.get(1, 11)?.is_none());
    // 之后照现在的样子重新整理。这期间新记了一条，不影响结果。
    let task = e.maintain(200, &dm_info, Mode::Review, T + 607.)?.unwrap();
    mem.dm_add(11, "怕辣", false, "chat", T + 608.)?;
    let result = json!({"dm_memory":[{"add":"周末爱爬山，常去阳明山"},{"delete":kept}]});
    drop(e.finish_maintenance(task, Ok(completed(&result.to_string())), T + 609.)?);
    assert_eq!(texts(&mem)?, ["怕辣", "周末爱爬山，常去阳明山"]);
    Ok(())
}
