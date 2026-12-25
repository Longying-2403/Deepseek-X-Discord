//! 正跟着聊的时候，有人没 @ 它、接着让它办事。它不能只在嘴上说办了，要按他叫了它真的去办。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outgoing, Request, Step, proactive::Mode},
    models::{ChannelInfo, Completion, FileAttachment, IncomingMessage, Usage},
    net::HttpClient,
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::{Value, json};

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";

fn said(id: u64, author: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        author_id: author,
        author_name: format!("群友{author}"),
        channel_id: 100,
        guild_id: 1,
        text: text.into(),
        ..Default::default()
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
fn answer(actions: Value) -> Completion {
    Completion {
        content: json!({ "actions": actions }).to_string(),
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
    match step {
        Step::Request(r) => r,
        Step::Idle => panic!("没有问模型"),
        _ => panic!("不是请求"),
    }
}
fn ending(r: &Request<'_>) -> String {
    let payload = json!(r.payload());
    let last = payload["messages"].as_array().unwrap().last().unwrap();
    last["content"].as_str().unwrap().to_owned()
}
fn texts<'a>(e: &mut Engine<'a>, step: Step<'a>) -> Result<Vec<String>, rusqlite::Error> {
    let Step::Send(mut out) = step else {
        return Ok(Vec::new());
    };
    let mut all = Vec::new();
    while let Some(action) = e.next_send(&mut out)? {
        if let Outgoing::Text { text, .. } | Outgoing::Card { text, .. } = action {
            all.push(text);
        }
        e.acknowledge(&mut out, true)?;
    }
    Ok(all)
}

/// 有人 @ 过它、它回了，正跟着这场聊天。following 为假时只是平时看一眼。
fn engine<'a>(db: &'a Store, cfg: &'a AppConfig, following: bool) -> rusqlite::Result<Engine<'a>> {
    let mut e = Engine::new(db, cfg, Some(77))?.with_roll(|| 0.);
    e.settings
        .set(Scope::Guild(1), "proactive", &json!(true))
        .unwrap();
    if following {
        let call = IncomingMessage {
            mentions_bot: true,
            ..said(1, 11, "在吗")
        };
        e.handle_message(call, T)?;
        let req = request(e.start(100, &info(), T)?);
        let step = e.finish(
            req,
            Ok(answer(json!([{"type":"reply","messages":["在"]}]))),
            T,
        )?;
        assert_eq!(texts(&mut e, step)?, ["在"]);
    }
    Ok(e)
}

const CLAIM: &str = "办好了";

/// 没人 @ 它时，它写了 action，还说办好了。返回第一次问完以后发出去的话。
fn overheard(e: &mut Engine<'_>, action: Value) -> Result<Vec<String>, rusqlite::Error> {
    let req = request(e.start(100, &info(), T + 60.)?);
    assert_eq!(req.mode(), Mode::Proactive);
    let actions = json!([action, {"type":"reply","messages":[CLAIM]}]);
    let step = e.finish(req, Ok(answer(actions)), T + 61.)?;
    texts(e, step)
}

#[test]
fn a_request_in_an_ongoing_chat_is_answered_as_a_call() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    e.handle_message(said(2, 11, "进语音频道放首晴天"), T + 50.)?;
    e.handle_message(said(3, 12, "哈哈"), T + 51.)?;
    let song = json!({"type":"music","op":"play","query":"晴天","to":2});
    // 没办成的话不发，也不写进记录。
    assert!(overheard(&mut e, song)?.is_empty());
    assert_eq!(db.record_turns(100)?.len(), 2);
    let outcome: String = db.connection().query_row(
        "SELECT outcome FROM usage WHERE kind='proactive'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(outcome, "discarded");
    // 马上按他叫了它重来，不用等下一次看。
    let req = request(e.start(100, &info(), T + 61.)?);
    assert_eq!(req.mode(), Mode::Mention);
    let text = ending(&req);
    assert!(text.contains("进语音频道放首晴天") && text.contains("哈哈"));
    assert!(text.contains("（#2 在叫你"), "{text}");
    let reply = answer(json!([{"type":"reply","to":2,"messages":["先进个语音频道"]}]));
    let step = e.finish(req, Ok(reply), T + 62.)?;
    assert_eq!(texts(&mut e, step)?, ["先进个语音频道"]);
    assert!(e.pending(100).is_empty());
    assert_eq!(db.count_usage(DAY, 1, "mention")?, 2);
    assert_eq!(db.count_usage(DAY, 1, "proactive")?, 1);
    Ok(())
}

/// 没人 @ 它时，它写了一个动作以后怎么样。
#[derive(Debug, PartialEq)]
enum Fate {
    /// 当成叫了它，马上重来。
    Called,
    /// 办不了，“办好了”也不说。
    Silent,
    /// 和让它办事无关，话照常发。
    Said,
}

#[test]
fn everything_that_needs_a_call_counts_and_the_rest_does_not() -> Test {
    use Fate::*;
    let cfg = AppConfig::default();
    let http = HttpClient::new()?;
    let parser = dsbot::files::Parser::default();
    let svc = dsbot::engine::tools::Services::new(&http, &cfg, &parser, "fake", None);
    let cases = [
        (json!({"type":"music","op":"skip"}), Called),
        (
            json!({"type":"remind","in_minutes":10,"text":"关火"}),
            Called,
        ),
        // 说“取消了”是空话，要明确叫它。
        (json!({"type":"remind","op":"cancel","text":"关火"}), Silent),
        (json!({"type":"memory","add":"周五聚餐"}), Called),
        // 改人设卡要本人明确叫它。话照说，定期整理时会记下来。
        (json!({"type":"card","to":3,"text":"叫他老大"}), Said),
        (json!({"type":"read","to":2}), Called),
        // 改人设、操作电脑要明确叫它。
        (json!({"type":"persona","to":3,"text":"改成海盗"}), Silent),
        (
            json!({"type":"desktop","op":"open","target":"steam"}),
            Silent,
        ),
        // 它自己想查的，不是别人让它办的。
        (json!({"type":"who","name":"群友11"}), Said),
        (json!({"type":"recall","channel":"游戏"}), Said),
        // 带链接的那条不是文件，另有“主动读链接”管着。没有这条消息的也不算。
        (json!({"type":"read","to":3}), Said),
        (json!({"type":"read","to":99}), Said),
        (json!({"type":"react","to":3,"emoji":"👍"}), Said),
    ];
    for (action, fate) in cases {
        let db = Store::in_memory()?;
        let mut e = engine(&db, &cfg, true)?.with_tools(&svc);
        for key in ["proactive_links", "links"] {
            e.settings.set(Scope::Guild(1), key, &json!(false)).unwrap();
        }
        let mut file = said(2, 77, "这份");
        file.files.push(FileAttachment {
            filename: "笔记.txt".into(),
            size: 8,
            ..Default::default()
        });
        e.handle_message(file, T + 49.)?;
        e.handle_message(said(3, 77, "帮个忙 https://example.org/a"), T + 50.)?;
        let sent = overheard(&mut e, action.clone())?;
        assert_eq!(!sent.is_empty(), fate == Said, "{action}");
        // 只有一个人在说话，就是他要的，算在他最后那句上。
        let want: &[u64] = if fate == Called { &[3] } else { &[] };
        assert_eq!(called(&e), want, "{action}");
    }
    Ok(())
}

fn called(e: &Engine<'_>) -> Vec<u64> {
    let calls = e.pending(100).iter().filter(|m| m.trigger);
    calls.map(|m| m.message_id).collect()
}

#[test]
fn a_bystander_is_never_taken_for_the_one_who_asked() -> Test {
    use Fate::*;
    let cfg = AppConfig::default();
    let song = json!({"type":"music","op":"play","query":"晴天"});
    let to = |a: &Value, n: i32| {
        let mut a = a.clone();
        a["to"] = n.into();
        a
    };
    let answer_to = |n: i32| json!({"type":"reply","to":n,"messages":[CLAIM]});
    let plain = json!({"type":"reply","messages":[CLAIM]});
    let remind = json!({"type":"remind","in_minutes":10,"text":"关火"});
    let cancel = json!({"type":"remind","op":"cancel","text":"关火"});
    let card = json!({"type":"card","text":"笨蛋"});
    let stop = json!({"type":"music","op":"stop"});
    let note = json!({"type":"memory","add":"周五聚餐"});
    // 群友11 说了 #2，群友12 接着说了 #3。Called 都该算在 #2 上。
    let cases = [
        (json!([to(&song, 2), plain]), Called),
        // 没写是谁要的，看它在回谁。
        (json!([song, answer_to(2)]), Called),
        // 还是分不清，就谁都不算，也不说办了。
        (json!([song, plain]), Silent),
        (json!([song, answer_to(2), answer_to(3)]), Silent),
        (json!([to(&remind, 2), plain]), Called),
        (json!([remind, plain]), Silent),
        // 停歌要看他在不在那个语音频道里。它在回谁，不等于是谁要停。
        (json!([to(&stop, 2), plain]), Called),
        (json!([stop, answer_to(2)]), Silent),
        // 改谁的卡、取消谁的提醒，不能凭它写的编号。
        (json!([to(&card, 3), answer_to(2)]), Said),
        (json!([to(&cancel, 3), answer_to(2)]), Silent),
        (json!([note, answer_to(2)]), Called),
        // 它顺手想记一条，不耽误说话。
        (json!([note, plain]), Said),
    ];
    for (actions, fate) in cases {
        let db = Store::in_memory()?;
        let mut e = engine(&db, &cfg, true)?;
        e.handle_message(said(2, 11, "有件事"), T + 50.)?;
        e.handle_message(said(3, 12, "哈哈"), T + 51.)?;
        let req = request(e.start(100, &info(), T + 60.)?);
        let sent = texts_of(&mut e, req, actions.clone(), T + 61.)?;
        assert_eq!(!sent.is_empty(), fate == Said, "{actions}");
        let want: &[u64] = if fate == Called { &[2] } else { &[] };
        assert_eq!(called(&e), want, "{actions}");
    }
    Ok(())
}

#[test]
fn a_request_from_an_earlier_round_stays_with_the_one_who_made_it() -> Test {
    let cfg = AppConfig::default();
    let song = json!([{"type":"music","op":"play","query":"晴天","to":2},{"type":"reply","to":2,"messages":[CLAIM]}]);
    // 先是群友11 要的，它那时没理。后来说话的是别人，或者还是他自己。
    for (later, want) in [(12, &[][..]), (11, &[3][..])] {
        let db = Store::in_memory()?;
        let mut e = engine(&db, &cfg, true)?;
        e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
        let req = request(e.start(100, &info(), T + 60.)?);
        texts_of(&mut e, req, json!([]), T + 60.)?;
        e.handle_message(said(3, later, "在听吗"), T + 90.)?;
        let req = request(e.start(100, &info(), T + 100.)?);
        assert!(texts_of(&mut e, req, song.clone(), T + 101.)?.is_empty());
        assert_eq!(called(&e), want, "后来说话的是 {later}");
    }
    Ok(())
}

#[test]
fn a_request_deleted_while_it_was_thinking_is_not_pinned_on_someone_else() -> Test {
    let cfg = AppConfig::default();
    for named in [true, false] {
        let db = Store::in_memory()?;
        let mut e = engine(&db, &cfg, true)?;
        e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
        e.handle_message(said(3, 12, "哈哈"), T + 51.)?;
        let req = request(e.start(100, &info(), T + 60.)?);
        e.handle_delete(100, &[2])?;
        let mut song = json!({"type":"music","op":"play","query":"晴天"});
        let mut claim = json!({"type":"reply","messages":[CLAIM]});
        if named {
            (song["to"], claim["to"]) = (2.into(), 2.into());
        }
        let step = e.finish(req, Ok(answer(json!([song, claim]))), T + 61.)?;
        assert!(texts(&mut e, step)?.is_empty());
        // 看过就算看过了，不留着再看一遍。
        assert!(e.pending(100).is_empty());
    }
    Ok(())
}

#[test]
fn calling_too_often_cannot_be_worked_around_by_chatting_on() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    e.settings
        .set(Scope::Guild(1), "mention_rate_limit", &json!(1))
        .unwrap();
    // 一分钟里第二次 @ 它，这次先不理。
    let again = IncomingMessage {
        mentions_bot: true,
        ..said(2, 11, "放首晴天")
    };
    e.handle_message(again, T + 50.)?;
    let song = json!({"type":"music","op":"play","query":"晴天","to":2});
    assert!(overheard(&mut e, song)?.is_empty());
    assert!(called(&e).is_empty());
    Ok(())
}

#[test]
fn a_request_that_failed_is_not_tried_again_and_again() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
    let song = json!({"type":"music","op":"play","query":"晴天"});
    assert!(overheard(&mut e, song.clone())?.is_empty());
    let req = request(e.start(100, &info(), T + 61.)?);
    assert_eq!(req.mode(), Mode::Mention);
    let failure = Failure::Rejected {
        status: Some(503),
        usage: None,
    };
    let Step::Send(mut out) = e.finish(req, Err(failure), T + 62.)? else {
        panic!("该加个 ⚠️")
    };
    let mark = e.next_send(&mut out)?;
    assert!(matches!(mark, Some(Outgoing::React { message_id: 2, .. })));
    e.acknowledge(&mut out, true)?;
    drop(out);
    // 之后再看到这句，只当背景。
    e.handle_message(said(3, 11, "怎么没反应"), T + 700.)?;
    let mut at = T + 700.;
    let req = loop {
        at += 5.;
        assert!(at < T + 3000., "一直没再看");
        if let Step::Request(r) = e.start(100, &info(), at)? {
            break r;
        }
    };
    assert_eq!(req.mode(), Mode::Proactive);
    let mut again = song;
    again["to"] = 2.into();
    let actions = json!([again, {"type":"reply","to":2,"messages":[CLAIM]}]);
    let step = e.finish(req, Ok(answer(actions)), at + 1.)?;
    assert!(texts(&mut e, step)?.is_empty());
    assert!(called(&e).is_empty());
    Ok(())
}

#[test]
fn asking_and_then_saying_nothing_does_not_look_again_at_once() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    let mut at = T + 60.;
    let mut looks = Vec::new();
    for id in 2..26 {
        e.handle_message(said(id, 11, "他们自己聊"), at - 6.)?;
        let step = e.start(100, &info(), at)?;
        let Step::Request(req) = step else {
            at += 10.;
            continue;
        };
        assert_eq!(req.mode(), Mode::Proactive);
        looks.push(at);
        let note = json!([{"type":"memory","add":format!("第{id}件事")}]);
        assert!(texts_of(&mut e, req, note, at)?.is_empty());
        let req = request(e.start(100, &info(), at)?);
        assert_eq!(req.mode(), Mode::Mention);
        assert!(texts_of(&mut e, req, json!([]), at)?.is_empty());
        at += 10.;
    }
    // 十秒一句，它隔 30 秒以上才看一次。连着三次什么都没办成，就不再留意。
    assert_eq!(looks, [T + 60., T + 90., T + 120.]);
    Ok(())
}

fn texts_of<'a>(
    e: &mut Engine<'a>,
    req: Box<Request<'a>>,
    actions: Value,
    at: f64,
) -> Result<Vec<String>, rusqlite::Error> {
    let step = e.finish(req, Ok(answer(actions)), at)?;
    texts(e, step)
}

#[test]
fn private_notes_come_along_only_when_really_called() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let (cards, memory) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
    memory.dm_add(11, "养了一只叫团子的猫", false, "chat", T - 2.)?;
    db.set_dm_home(11, 1, Some(900))?;
    let mut e = Engine::new(&db, &cfg, Some(77))?
        .with_roll(|| 0.)
        .with_memory(&cards, &memory, T)?;
    e.settings
        .set(Scope::Guild(1), "proactive", &json!(true))
        .unwrap();
    let mut call = said(1, 12, "在吗");
    call.mentions_bot = true;
    e.handle_message(call, T)?;
    let req = request(e.start(100, &info(), T)?);
    texts_of(&mut e, req, json!([{"type":"reply","messages":["在"]}]), T)?;
    e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
    assert!(overheard(&mut e, json!({"type":"music","op":"play","query":"晴天"}))?.is_empty());
    let req = request(e.start(100, &info(), T + 61.)?);
    assert_eq!(req.mode(), Mode::Mention);
    assert!(
        !json!(req.payload())
            .to_string()
            .contains("养了一只叫团子的猫")
    );
    texts_of(
        &mut e,
        req,
        json!([{"type":"reply","messages":["放上了"]}]),
        T + 62.,
    )?;
    let mut call = said(3, 11, "你觉得呢");
    call.mentions_bot = true;
    e.handle_message(call, T + 70.)?;
    let req = request(e.start(100, &info(), T + 70.)?);
    assert!(
        json!(req.payload())
            .to_string()
            .contains("养了一只叫团子的猫")
    );
    Ok(())
}

#[test]
fn what_someone_asks_for_mid_chat_is_really_done() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let (cards, memory) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
    let mut e = engine(&db, &cfg, true)?.with_memory(&cards, &memory, T)?;
    e.handle_message(said(2, 11, "周五聚餐，帮我们记一下"), T + 50.)?;
    let note = json!({"type":"memory","add":"周五聚餐"});
    assert!(overheard(&mut e, note.clone())?.is_empty());
    assert!(memory.entries(1)?.is_empty());
    let req = request(e.start(100, &info(), T + 61.)?);
    // 只办他要的这件。卡是本人的东西，没有明确叫它就不改。
    let done = json!([note, {"type":"card","to":2,"text":"笨蛋"}, {"type":"reply","to":2,"messages":["记住了"]}]);
    assert_eq!(texts_of(&mut e, req, done, T + 62.)?, ["记住了"]);
    assert_eq!(memory.entries(1)?[0].text, "周五聚餐");
    assert!(cards.get(1, 11)?.is_none());
    Ok(())
}

/// 群友11 说了 #2，群友12 说了 #3，后者按叫了它重来一轮。那一轮它写了 done，返回发出去的话。
fn beside(e: &mut Engine<'_>, done: Value) -> Result<Vec<String>, rusqlite::Error> {
    e.handle_message(said(2, 11, "会议那条提醒取消吧"), T + 50.)?;
    e.handle_message(said(3, 12, "记一下周五聚餐"), T + 51.)?;
    let note =
        json!([{"type":"memory","add":"周五聚餐"},{"type":"reply","to":3,"messages":[CLAIM]}]);
    let req = request(e.start(100, &info(), T + 60.)?);
    assert!(texts_of(e, req, note, T + 61.)?.is_empty());
    assert_eq!(called(e), [3]);
    let req = request(e.start(100, &info(), T + 61.)?);
    assert_eq!(req.mode(), Mode::Mention);
    texts_of(e, req, done, T + 62.)
}

#[test]
fn in_the_round_that_follows_everyone_keeps_their_own_name() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    let add = "INSERT INTO reminders(owner_id,owner_name,guild_id,channel_id,dm,private,targets,text,due_at,created_at,status)
               VALUES (?1,'某人',1,100,0,0,'[]','会议',?2,0,'set')";
    for user in [11, 12] {
        db.connection().execute(add, (user, T + 9000.))?;
    }
    let cancel = json!([{"type":"remind","op":"cancel","text":"会议","to":2},{"type":"reply","to":3,"messages":["好"]}]);
    let sent = beside(&mut e, cancel)?;
    assert!(
        sent.iter()
            .any(|t| t.contains("群友11，查看、取消提醒要 @ 我说")),
        "{sent:?}"
    );
    let left = "SELECT COUNT(*) FROM reminders WHERE status='set'";
    let left: i64 = db.connection().query_row(left, [], |r| r.get(0))?;
    assert_eq!(left, 2, "谁的提醒都不该取消");
    Ok(())
}

#[test]
fn a_new_reminder_in_that_round_belongs_to_the_one_who_said_it() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    let add = json!([{"type":"remind","in_minutes":10,"text":"关火","to":2},{"type":"reply","to":3,"messages":["好"]}]);
    let sent = beside(&mut e, add)?;
    assert!(sent.iter().any(|t| t.contains("群友11")), "{sent:?}");
    let owner = "SELECT owner_id FROM reminders";
    let owner: i64 = db.connection().query_row(owner, [], |r| r.get(0))?;
    assert_eq!(owner, 11);
    Ok(())
}

#[test]
fn an_older_reminder_of_someone_else_is_not_claimed_to_be_set() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    // 群友11 先说了 #2，它那时没理。后来群友12 让它记一件事。
    e.handle_message(said(2, 11, "十分钟后提醒我关火"), T + 50.)?;
    let req = request(e.start(100, &info(), T + 60.)?);
    texts_of(&mut e, req, json!([]), T + 60.)?;
    e.handle_message(said(3, 12, "记一下周五聚餐"), T + 90.)?;
    let req = request(e.start(100, &info(), T + 100.)?);
    let note = json!({"type":"memory","add":"周五聚餐"});
    assert!(texts_of(&mut e, req, json!([note]), T + 101.)?.is_empty());
    let req = request(e.start(100, &info(), T + 101.)?);
    let late = json!([{"type":"remind","in_minutes":10,"text":"关火","to":2},{"type":"reply","messages":["都记下了"]}]);
    let sent = texts_of(&mut e, req, late, T + 102.)?;
    assert!(
        sent.iter()
            .any(|t| t.contains("分不清是谁要的提醒，这次没设")),
        "{sent:?}"
    );
    let all: i64 = db
        .connection()
        .query_row("SELECT COUNT(*) FROM reminders", [], |r| r.get(0))?;
    assert_eq!(all, 0);
    Ok(())
}

#[test]
fn notes_and_confirm_buttons_count_as_doing_something() -> Test {
    for action in [
        json!({"type":"memory","add":"周五聚餐"}),
        json!({"type":"remind","in_minutes":10,"text":"关火"}),
    ] {
        let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
        let (cards, memory) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
        let mut e = engine(&db, &cfg, true)?.with_memory(&cards, &memory, T)?;
        for i in 0..5 {
            let at = T + 60. + 60. * i as f64;
            e.handle_message(said(10 + i, 11, "再记一件"), at - 6.)?;
            let req = request(e.start(100, &info(), at)?);
            assert_eq!(req.mode(), Mode::Proactive, "{action} 第 {i} 次");
            assert!(texts_of(&mut e, req, json!([action]), at)?.is_empty());
            let mut done = action.clone();
            if done["type"] == "memory" {
                done["add"] = format!("第{i}件事").into();
            } else {
                done["text"] = format!("第{i}件事").into();
            }
            let req = request(e.start(100, &info(), at)?);
            texts_of(&mut e, req, json!([done]), at)?;
        }
    }
    Ok(())
}

#[test]
fn requests_that_were_carried_out_do_not_end_the_conversation() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    // 每次都只加个表情，不说话。
    for i in 0..5 {
        let at = T + 60. + 60. * i as f64;
        e.handle_message(said(10 + i, 11, "再放一首"), at - 6.)?;
        let req = request(e.start(100, &info(), at)?);
        assert_eq!(req.mode(), Mode::Proactive, "第 {i} 次");
        let song = json!([{"type":"music","op":"play","query":"晴天"}]);
        assert!(texts_of(&mut e, req, song, at)?.is_empty());
        let req = request(e.start(100, &info(), at)?);
        assert_eq!(req.mode(), Mode::Mention);
        let hint = ending(&req);
        let (_, sid) = hint.rsplit_once("（#").unwrap();
        let sid: i32 = sid.split(' ').next().unwrap().parse()?;
        let react = json!([{"type":"react","to":sid,"emoji":"👌"}]);
        texts_of(&mut e, req, react, at)?;
    }
    Ok(())
}

#[test]
fn a_bubble_does_not_claim_what_it_cannot_do() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = Engine::new(&db, &cfg, None)?.with_roll(|| 0.);
    e.settings
        .set(Scope::Channel(100), "bubble", &json!("high"))
        .unwrap();
    e.register(100, 1, None, None, None)?;
    e.handle_message(said(2, 11, "晚点听歌"), T)?;
    let mut at = T + 60.;
    let req = loop {
        at += 600.;
        assert!(at < T + 200_000., "一直没冒泡");
        if let Step::Request(r) = e.start(100, &info(), at)? {
            break r;
        }
    };
    assert_eq!(req.mode(), Mode::Bubble);
    let song =
        json!([{"type":"music","op":"play","query":"晴天"},{"type":"reply","messages":[CLAIM]}]);
    assert!(texts_of(&mut e, req, song, at)?.is_empty());
    assert!(called(&e).is_empty());
    Ok(())
}

#[test]
fn a_glance_at_other_peoples_chat_is_never_a_call() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, false)?;
    e.handle_message(said(2, 11, "谁来放首歌"), T + 25.)?;
    let song = json!({"type":"music","op":"play","query":"晴天","to":1});
    // 不去放，也不说放了。
    assert!(overheard(&mut e, song)?.is_empty());
    assert!(e.pending(100).is_empty());
    Ok(())
}

#[test]
fn a_changed_request_is_asked_again_as_it_reads_now_and_a_deleted_one_is_dropped() -> Test {
    let cfg = AppConfig::default();
    let song = || json!([{"type":"music","op":"play","query":"晴天","to":2},{"type":"reply","to":2,"messages":[CLAIM]}]);
    for deleted in [false, true] {
        let db = Store::in_memory()?;
        let mut e = engine(&db, &cfg, true)?;
        e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
        let req = request(e.start(100, &info(), T + 60.)?);
        if deleted {
            e.handle_delete(100, &[2])?;
        } else {
            e.handle_edit(said(2, 11, "放首稻香"), true, T + 60.5)?;
        }
        let step = e.finish(req, Ok(answer(song())), T + 61.)?;
        assert!(texts(&mut e, step)?.is_empty());
        let next = e.start(100, &info(), T + 61.)?;
        if deleted {
            assert!(matches!(next, Step::Idle));
        } else {
            let req = request(next);
            assert_eq!(req.mode(), Mode::Mention);
            let text = ending(&req);
            assert!(text.contains("放首稻香") && !text.contains("晴天"));
        }
    }
    Ok(())
}

#[test]
fn two_people_asking_at_once_are_both_heard() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    e.handle_message(said(2, 11, "放首晴天"), T + 50.)?;
    e.handle_message(said(3, 12, "十分钟后提醒我关火"), T + 51.)?;
    e.handle_message(said(4, 13, "哈哈"), T + 52.)?;
    let req = request(e.start(100, &info(), T + 60.)?);
    let actions = json!([{"type":"music","op":"play","query":"晴天","to":2},
        {"type":"remind","in_minutes":10,"text":"关火","to":3},{"type":"reply","messages":[CLAIM]}]);
    let step = e.finish(req, Ok(answer(actions)), T + 61.)?;
    assert!(texts(&mut e, step)?.is_empty());
    let req = request(e.start(100, &info(), T + 61.)?);
    assert_eq!(req.mode(), Mode::Mention);
    // 各算各的，提醒不会记到点歌的人头上。
    assert!(ending(&req).contains("（#2、#3 在叫你"), "{}", ending(&req));
    Ok(())
}

#[test]
fn a_bot_message_is_never_the_one_who_asked() -> Test {
    let (cfg, db) = (AppConfig::default(), Store::in_memory()?);
    let mut e = engine(&db, &cfg, true)?;
    e.handle_message(said(2, 11, "放点什么好呢"), T + 50.)?;
    let machine = IncomingMessage {
        is_bot: true,
        ..said(3, 500, "放首晴天")
    };
    e.handle_message(machine, T + 51.)?;
    let song = json!({"type":"music","op":"play","query":"晴天","to":3});
    assert!(overheard(&mut e, song)?.is_empty());
    assert_eq!(called(&e), [2]);
    Ok(())
}
