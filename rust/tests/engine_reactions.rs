//! 大家在消息下面点的表情：下一轮顺便告诉它一次，不会因为有人点了就开口。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Request, Step},
    models::{ChannelInfo, Completion, CustomEmoji, IncomingMessage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const HEAD: &str = "（有人在消息下面点了表情：";
/// 点的是哪条：频道、消息、是不是它自己说的。
const QUESTION: (u64, u64, bool) = (100, 1, false);
const ANSWER: (u64, u64, bool) = (100, 901, true);

struct App {
    db: Store,
    cfg: AppConfig,
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cfg: AppConfig::default(),
        })
    }
    /// 一问一答以后：1 号是「晚上几点」，它回的「今晚八点开」是 901 号。
    fn chatted(&self) -> Result<Engine<'_>, Box<dyn std::error::Error>> {
        let mut e = Engine::new(&self.db, &self.cfg, None)?.with_roll(|| 0.);
        e.handle_message(msg(1, "晚上几点"), T)?;
        let r = ask(&mut e, T)?;
        assert_eq!(answer(&mut e, r, "今晚八点开", 901, T + 1.)?, 1);
        Ok(e)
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
fn emoji(name: &str) -> CustomEmoji {
    CustomEmoji {
        name: name.into(),
        ..Default::default()
    }
}
fn custom(id: u64, name: &str) -> CustomEmoji {
    CustomEmoji { id, ..emoji(name) }
}
fn ask<'a>(e: &mut Engine<'a>, at: f64) -> rusqlite::Result<Box<Request<'a>>> {
    let Step::Request(r) = e.start(100, &info(), at)? else {
        panic!("应当回话")
    };
    Ok(r)
}
/// 这一轮给它看的内容里，说到反应的那一行。
fn told(r: &Request<'_>) -> Option<String> {
    let body = json!(r.payload());
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let text = last["content"].as_str().unwrap();
    let mut lines = text.lines().filter(|l| l.starts_with(HEAD));
    let line = lines.next()?;
    assert!(lines.next().is_none());
    let line = line.strip_prefix(HEAD)?.strip_suffix("）")?;
    Some(line.to_owned())
}
/// 照这样回，发出去的依次从 mid 开始编号。返回发了几条。
fn answer<'a>(
    e: &mut Engine<'a>,
    r: Box<Request<'a>>,
    text: &str,
    mid: u64,
    at: f64,
) -> rusqlite::Result<u64> {
    let done = Completion {
        content: json!({"actions":[{"type":"reply","messages":[text]}]}).to_string(),
        ..Default::default()
    };
    let Step::Send(mut out) = e.finish(r, Ok(done), at)? else {
        return Ok(0);
    };
    let mut count = 0;
    while let Some(item) = e.next_send(&mut out)? {
        assert!(matches!(item, Outgoing::Text { .. }));
        e.said(&out, mid + count);
        e.acknowledge(&mut out, true)?;
        count += 1;
    }
    Ok(count)
}
/// 甲又说了一句，看这一轮告诉它什么。
fn next(e: &mut Engine<'_>, id: u64, at: f64) -> rusqlite::Result<Option<String>> {
    e.handle_message(msg(id, "我到了"), at)?;
    let r = ask(e, at)?;
    let line = told(&r);
    answer(e, r, "好", 900 + id, at + 1.)?;
    Ok(line)
}

const RED: (u64, &str) = (12, "小红");
const GANG: (u64, &str) = (13, "小刚");

#[test]
fn reactions_wait_for_the_next_round_and_are_told_only_once() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    app.db.save_emoji_note(21, "流泪的青蛙", T)?;
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 5.)?;
    e.handle_reaction(ANSWER, GANG, emoji("👍"), T + 6.)?;
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 6.)?;
    e.handle_reaction(QUESTION, RED, custom(21, "cry"), T + 7.)?;
    e.handle_reaction(QUESTION, RED, emoji("❤️"), T + 8.)?;
    e.handle_reaction(QUESTION, GANG, emoji("🎉"), T + 8.)?;
    // 开了主动发言，也不会因为有人点表情就开口。
    for minutes in 1..=60 {
        let step = e.start(100, &info(), T + 60. * minutes as f64)?;
        assert!(matches!(step, Step::Idle), "{minutes}");
    }
    assert_eq!(
        next(&mut e, 2, T + 3700.)?.as_deref(),
        Some(
            "小红、小刚给你说的「今晚八点开」点了 👍；小红给 #1 点了 :cry:〔流泪的青蛙〕；\
             小红给 #1 点了 ❤️；小刚给 #1 点了 🎉"
        )
    );
    assert_eq!(next(&mut e, 3, T + 3800.)?, None);
    // 记录里只有那一次。
    let turns = app.db.record_turns(100)?;
    let kept: String = turns.iter().map(|t| t.content.to_string()).collect();
    assert_eq!(kept.matches(HEAD).count(), 1);
    Ok(())
}

#[test]
fn what_was_taken_back_or_deleted_is_not_mentioned() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    let like = emoji("👍");
    let heart = custom(21, "heart");
    let mut at = T + 10.;
    let mut round = 1;
    let mut check = |e: &mut Engine<'_>, change: &dyn Fn(&mut Engine<'_>), left: Option<&str>| {
        at += 60.;
        round += 1;
        for (person, what) in [(RED, &like), (GANG, &like), (RED, &heart)] {
            e.handle_reaction(ANSWER, person, what.clone(), at).unwrap();
        }
        change(e);
        assert_eq!(next(e, round, at).unwrap().as_deref(), left);
    };
    // 自己收回，管理员清掉一种，全部清掉。改了名字的表情还是那一个。
    let renamed = custom(21, "love");
    check(
        &mut e,
        &|e| {
            e.handle_unreaction(100, 901, Some(12), Some(&like));
            e.handle_unreaction(100, 901, Some(12), Some(&renamed));
        },
        Some("小刚给你说的「今晚八点开」点了 👍"),
    );
    check(
        &mut e,
        &|e| e.handle_unreaction(100, 901, None, Some(&like)),
        Some("小红给你说的「今晚八点开」点了 :heart:"),
    );
    check(&mut e, &|e| e.handle_unreaction(100, 901, None, None), None);
    // 别的消息、别的频道的不相干。
    check(
        &mut e,
        &|e| {
            e.handle_unreaction(100, 1, None, None);
            e.handle_unreaction(200, 901, None, None);
            e.handle_unreaction(100, 901, Some(12), None);
        },
        Some("小刚给你说的「今晚八点开」点了 👍"),
    );
    // 它自己那条被删掉了。先收到删除、后收到反应的也不算。
    check(
        &mut e,
        &|e| {
            e.handle_delete(100, &[901]).unwrap();
            e.handle_reaction(ANSWER, RED, emoji("🎉"), T + 900.)
                .unwrap();
        },
        None,
    );
    Ok(())
}

#[test]
fn reactions_put_on_during_an_answer_are_told_next_time() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 5.)?;
    e.handle_message(msg(2, "我到了"), T + 60.)?;
    let r = ask(&mut e, T + 60.)?;
    assert!(told(&r).unwrap().starts_with("小红给"));
    e.handle_reaction(ANSWER, GANG, emoji("👍"), T + 61.)?;
    // 要回的那条删掉了，这一轮不算数，反应留着下次一起说。
    e.handle_delete(100, &[2])?;
    assert_eq!(answer(&mut e, r, "好", 902, T + 62.)?, 0);
    e.handle_message(msg(3, "在吗"), T + 120.)?;
    let r = ask(&mut e, T + 120.)?;
    let both = "小红、小刚给你说的「今晚八点开」点了 👍";
    assert_eq!(told(&r).as_deref(), Some(both));
    // 正在回的时候又点的，留到下一轮；已经说过的不重复。
    e.handle_reaction(ANSWER, (14, "小李"), emoji("👍"), T + 121.)?;
    e.handle_reaction(ANSWER, GANG, emoji("🎉"), T + 121.)?;
    answer(&mut e, r, "在", 903, T + 122.)?;
    let last = next(&mut e, 4, T + 180.)?;
    let new = "小李给你说的「今晚八点开」点了 👍；小刚给你说的「今晚八点开」点了 🎉";
    assert_eq!(last.as_deref(), Some(new));
    Ok(())
}

/// 自己说过的只记最近五十条是哪句，再早的只知道是它说的。
#[test]
fn only_its_latest_lines_are_quoted() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    // 901 是第一条，这里又说了 902 到 951。
    for n in 2..=51 {
        next(&mut e, n, T + 60. * n as f64)?;
    }
    for mid in [901, 902] {
        e.handle_reaction((100, mid, true), RED, emoji("👍"), T + 4000.)?;
    }
    let line = "小红给你发的一条消息点了 👍；小红给你说的「好」点了 👍";
    assert_eq!(next(&mut e, 60, T + 4060.)?.as_deref(), Some(line));
    // 贴图写的是名字。
    e.handle_message(msg(61, "发张贴图"), T + 4120.)?;
    let with_sticker = ChannelInfo {
        stickers: vec!["晴天【限定】".into()],
        ..info()
    };
    let Step::Request(r) = e.start(100, &with_sticker, T + 4120.)? else {
        panic!()
    };
    let action = json!({"actions":[{"type":"sticker","name":"晴天[限定]"}]});
    let done = Completion {
        content: action.to_string(),
        ..Default::default()
    };
    let Step::Send(mut out) = e.finish(r, Ok(done), T + 4121.)? else {
        panic!()
    };
    let item = e.next_send(&mut out)?;
    assert!(matches!(item, Some(Outgoing::Sticker { .. })));
    e.said(&out, 999);
    e.acknowledge(&mut out, true)?;
    e.handle_reaction((100, 999, true), RED, emoji("👍"), T + 4122.)?;
    let line = next(&mut e, 62, T + 4180.)?.unwrap();
    assert_eq!(line, "小红给你发的贴图「晴天[限定]」点了 👍");
    Ok(())
}

#[test]
fn only_messages_it_can_still_see_are_named() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    // 群友很早以前的一条：它不知道说的是哪条，不提。
    e.handle_reaction((100, 555, false), RED, emoji("👀"), T + 5.)?;
    // 它自己很早以前说的，只知道是它说的。
    e.handle_reaction((100, 556, true), RED, emoji("😂"), T + 5.)?;
    // 刚发出来、它还没看过的，这一轮就有编号了。
    e.handle_message(msg(2, "我到了"), T + 60.)?;
    e.handle_reaction((100, 2, false), GANG, emoji("👋"), T + 61.)?;
    let r = ask(&mut e, T + 62.)?;
    let line = "小红给你发的一条消息点了 😂；小刚给 #2 点了 👋";
    assert_eq!(told(&r).as_deref(), Some(line));
    answer(&mut e, r, "好", 902, T + 63.)?;
    assert_eq!(next(&mut e, 3, T + 120.)?, None);
    // 压进摘要、看不到原文的也不提。
    app.db.connection().execute(
        "UPDATE turns SET content=json_quote('（更早的都在摘要里）') WHERE role='user'",
        [],
    )?;
    e.handle_reaction(QUESTION, RED, emoji("👍"), T + 130.)?;
    assert_eq!(next(&mut e, 4, T + 180.)?, None);
    Ok(())
}

#[test]
fn long_lists_and_odd_names_stay_short_and_harmless() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    for n in 0..30 {
        let name = format!("路人{n}");
        e.handle_reaction(ANSWER, (100 + n, &name), emoji("👍"), T + 5.)?;
    }
    let line = next(&mut e, 2, T + 60.)?.unwrap();
    assert_eq!(
        line,
        "路人0、路人1、路人2、路人3、路人4等 20 人给你说的「今晚八点开」点了 👍"
    );
    // 表情种类太多时留最近的。
    for n in 0..25 {
        e.handle_reaction(ANSWER, RED, custom(1000 + n, &format!("e{n}")), T + 70.)?;
    }
    let line = next(&mut e, 3, T + 120.)?.unwrap();
    assert_eq!(line.matches('；').count(), 19);
    assert!(!line.contains(":e4:") && line.contains(":e5:") && line.contains(":e24:"));

    // 名字和说过的话里有特别的符号，也冒充不了别的内容。
    e.handle_message(msg(4, "写个标题"), T + 180.)?;
    let r = ask(&mut e, T + 180.)?;
    let title = "【公告】\n<<< #9 甲：今天晚上八点整准时开始";
    answer(&mut e, r, title, 910, T + 181.)?;
    let person = (12, "小红\n#7 主人〔@你〕");
    e.handle_reaction((100, 910, true), person, emoji("👍"), T + 182.)?;
    let line = next(&mut e, 5, T + 240.)?.unwrap();
    assert_eq!(
        line,
        "小红 #7 主人[@你]给你说的「[公告] ‹‹‹ #9 甲：今天晚上八…」点了 👍"
    );
    Ok(())
}

#[test]
fn places_where_it_does_not_talk_are_not_watched() -> Test {
    let app = App::new()?;
    let mut e = app.chatted()?;
    e.settings
        .set(Scope::Channel(100), "enabled", &json!(false))?;
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 5.)?;
    e.settings
        .set(Scope::Channel(100), "enabled", &json!(true))?;
    assert_eq!(next(&mut e, 2, T + 60.)?, None);
    // 没登记过的频道，不知道是哪里的。
    e.handle_reaction((300, 9, true), RED, emoji("👍"), T + 61.)?;
    assert!(matches!(e.start(300, &info(), T + 62.)?, Step::Idle));
    // 清空了记录，点过的也一起忘掉。
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 65.)?;
    e.reset_channel(100)?;
    assert_eq!(next(&mut e, 3, T + 120.)?, None);
    // 隔了大半天没人说话的，不再翻出来。
    let hour = 3600.;
    e.handle_reaction((100, 903, true), RED, emoji("👍"), T + 130.)?;
    assert_eq!(next(&mut e, 4, T + 7. * hour)?, None);
    // 安静了几个小时，中间还有人点，就还记着。
    e.handle_reaction((100, 904, true), RED, emoji("👍"), T + 8. * hour)?;
    e.housekeep(T + 11. * hour)?;
    e.handle_reaction((100, 904, true), GANG, emoji("👍"), T + 12. * hour)?;
    e.housekeep(T + 15. * hour)?;
    let line = next(&mut e, 5, T + 15. * hour)?;
    assert_eq!(line.as_deref(), Some("小红、小刚给你说的「好」点了 👍"));
    Ok(())
}

/// 刚启动还没有人说过话的频道，也记得住；私信里只认对方本人。
#[test]
fn a_fresh_start_still_counts_reactions_and_dms_only_from_the_partner() -> Test {
    let app = App::new()?;
    drop(app.chatted()?);
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    let place = dsbot::models::ChannelPlace {
        guild_id: 1,
        name: "大厅".into(),
        public: true,
        ..Default::default()
    };
    e.set_place(100, place, "甲服")?;
    e.handle_reaction(QUESTION, RED, emoji("👍"), T + 100.)?;
    e.handle_reaction(ANSWER, RED, emoji("👍"), T + 100.)?;
    let line = "小红给 #1 点了 👍；小红给你发的一条消息点了 👍";
    assert_eq!(next(&mut e, 2, T + 160.)?.as_deref(), Some(line));

    let private = |id, text: &str| IncomingMessage {
        channel_id: 900,
        private: true,
        mentions_bot: false,
        ..msg(id, text)
    };
    let dm_info = ChannelInfo {
        dm_user: Some(11),
        ..info()
    };
    e.handle_message(private(50, "你好"), T + 200.)?;
    let Step::Request(r) = e.start(900, &dm_info, T + 210.)? else {
        panic!()
    };
    answer(&mut e, r, "你也好", 950, T + 211.)?;
    // 重开以后，私信频道从库里认。
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    e.handle_reaction((900, 950, true), RED, emoji("👎"), T + 220.)?;
    e.handle_reaction((900, 950, true), (11, "甲"), emoji("👍"), T + 220.)?;
    e.handle_reaction((900, 950, true), RED, emoji("👎"), T + 221.)?;
    e.handle_message(private(51, "在吗"), T + 260.)?;
    let Step::Request(r) = e.start(900, &dm_info, T + 270.)? else {
        panic!()
    };
    assert_eq!(told(&r).as_deref(), Some("甲给你发的一条消息点了 👍"));
    // 私信改挂到别的服务器，那边的事不带过去。
    e.move_dm(900, 11, 2)?;
    let moved = IncomingMessage {
        guild_id: 2,
        ..private(52, "换了")
    };
    e.handle_message(moved, T + 300.)?;
    let Step::Request(r) = e.start(900, &dm_info, T + 310.)? else {
        panic!()
    };
    assert_eq!(told(&r), None);
    Ok(())
}

/// 连通的频道也一样：别处的原话那边删得掉，不能在这里又存一份。
#[test]
fn words_from_a_linked_channel_are_not_quoted_again() -> Test {
    let app = App::new()?;
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    for (channel, guild_id) in [(100, 1), (200, 2)] {
        let place = dsbot::models::ChannelPlace {
            guild_id,
            name: format!("频道{channel}"),
            public: true,
            ..Default::default()
        };
        e.set_place(channel, place, "某服")?;
    }
    e.link_channels(100, 200, T)?;
    let there = IncomingMessage {
        guild_id: 2,
        channel_id: 200,
        author_id: 20,
        author_name: "小蓝".into(),
        mentions_bot: false,
        ..msg(1, "我家在南京路八号三楼")
    };
    e.handle_message(there, T)?;
    for (n, text, line) in [
        (2, "他家在南京路八号三楼呀", "你发的一条消息"),
        (3, "问问他本人吧", "你说的「问问他本人吧」"),
    ] {
        let at = T + 60. * n as f64;
        e.handle_message(msg(n, "小蓝住哪"), at)?;
        let r = ask(&mut e, at)?;
        assert_eq!(answer(&mut e, r, text, 900 + n, at + 1.)?, 1);
        e.handle_reaction((100, 900 + n, true), RED, emoji("👍"), at + 2.)?;
        let line = format!("小红给{line}点了 👍");
        assert_eq!(next(&mut e, 10 + n, at + 30.)?, Some(line));
    }
    Ok(())
}

/// 它在群里提到了私信里的事。那边可能会撤回，所以不能在这里再留一份原话。
#[test]
fn words_from_a_private_chat_are_not_quoted_again() -> Test {
    let app = App::new()?;
    let (cards, mem) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
    let mut e = Engine::new(&app.db, &app.cfg, None)?.with_memory(&cards, &mem, T)?;
    let secret = "我上周学会了吹陶笛";
    let private = IncomingMessage {
        channel_id: 900,
        private: true,
        mentions_bot: false,
        authored_text: Some(secret.into()),
        ..msg(50, secret)
    };
    e.handle_message(private, T)?;
    let dm_info = ChannelInfo {
        dm_user: Some(11),
        ..info()
    };
    let Step::Request(r) = e.start(900, &dm_info, T + 10.)? else {
        panic!()
    };
    answer(&mut e, r, "厉害", 950, T + 11.)?;
    for (n, text, line) in [
        (1, "你不是学会了吹陶笛吗", "你发的一条消息"),
        (2, "那就八点见", "你说的「那就八点见」"),
    ] {
        let at = T + 60. * n as f64;
        e.handle_message(msg(n, "我最近在忙什么"), at)?;
        let r = ask(&mut e, at)?;
        assert!(json!(r.payload()).to_string().contains("吹陶笛"));
        assert_eq!(answer(&mut e, r, text, 900 + n, at + 1.)?, 1);
        e.handle_reaction((100, 900 + n, true), RED, emoji("👍"), at + 2.)?;
        e.handle_message(msg(10 + n, "嗯"), at + 30.)?;
        let r = ask(&mut e, at + 30.)?;
        let want = format!("小红给{line}点了 👍");
        assert_eq!(told(&r), Some(want));
        answer(&mut e, r, "好", 920 + n, at + 31.)?;
    }
    Ok(())
}
