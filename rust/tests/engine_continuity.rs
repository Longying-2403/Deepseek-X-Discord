//! 叫了它就要回。别处的改动、别人的操作不能让正在进行的回复悄悄消失，和 Python 版一致。
//! 真的和这一轮有关的变化（撤回附上的记忆、改本频道的设置）要重新回答，不能丢掉点名。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Outgoing, Request, Step, compact::Mode},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage, Usage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store, usage::UsageRecord},
};
use serde_json::{Value, json};

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";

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
    /// 甲服（1）的 100、300，乙服（2）的 200。
    fn engine(&self) -> rusqlite::Result<Engine<'_>> {
        let mut e =
            Engine::new(&self.db, &self.cfg, None)?.with_memory(&self.cards, &self.mem, T)?;
        e.set_place(100, place(1, "闲聊"), "甲服")?;
        e.set_place(300, place(1, "游戏"), "甲服")?;
        e.set_place(200, place(2, "大厅"), "乙服")?;
        Ok(e)
    }
    fn stored(&self, id: i64) -> rusqlite::Result<String> {
        Ok(self
            .db
            .record_turns(id)?
            .iter()
            .map(|t| t.content.to_string())
            .collect())
    }
    fn calls(&self) -> rusqlite::Result<u64> {
        Ok(self.db.day_stats(DAY, None, None)?.calls)
    }
}
fn place(guild: u64, name: &str) -> ChannelPlace {
    ChannelPlace {
        guild_id: guild,
        name: name.into(),
        public: true,
        ..Default::default()
    }
}
fn msg(channel: u64, mid: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        author_id: 11,
        author_name: "甲".into(),
        message_id: mid,
        channel_id: channel,
        guild_id: if channel == 200 { 2 } else { 1 },
        text: text.into(),
        mentions_bot: true,
        ..Default::default()
    }
}
fn info() -> ChannelInfo {
    ChannelInfo {
        channel_name: "闲聊".into(),
        bot_name: "小D".into(),
        guild_name: "甲服".into(),
        ..Default::default()
    }
}
fn output(actions: Value) -> Completion {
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
fn reply(text: &str) -> Completion {
    output(json!([{"type":"reply","messages":[text]}]))
}
fn req(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(r) = step else {
        panic!("没有发起请求")
    };
    r
}
/// 发完这一轮，返回真正发出去的文字。
fn sent(e: &mut Engine<'_>, step: Step<'_>) -> rusqlite::Result<Vec<String>> {
    let mut texts = Vec::new();
    if let Step::Send(mut out) = step {
        while let Some(item) = e.next_send(&mut out)? {
            if let Outgoing::Text { text, .. } = item {
                texts.push(text);
            }
            e.acknowledge(&mut out, true)?;
        }
    }
    Ok(texts)
}

type Change = fn(&mut Engine<'_>, &Fixture) -> Test;

#[test]
fn verify_removing_ping_without_changing_displayed_text() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let mut call = msg(100, 2, "@小D 记住周五开黑");
    e.handle_message(call.clone(), T)?;
    let r = req(e.start(100, &info(), T)?);
    call.mentions_bot = false;
    e.handle_edit(call, true, T + 1.)?;
    let answer = output(json!([{"type":"memory","op":"add","text":"周五开黑"}]));
    drop(e.finish(r, Ok(answer), T + 2.)?);
    assert!(
        f.mem.entries(1)?.is_empty(),
        "撤掉真正的点名后仍写入长期记忆"
    );
    assert!(matches!(e.start(100, &info(), T + 3.)?, Step::Idle));
    Ok(())
}

#[test]
fn edits_compare_authored_content_and_uploads_but_ignore_link_previews() -> Test {
    use dsbot::{
        discord::incoming::{Context, convert},
        net::HttpClient,
    };
    use std::collections::HashSet;

    let http = HttpClient::new()?;
    let ctx = Context {
        bot_id: 999,
        dm_guild: None,
        parent: None,
        category: None,
        aliases: &[],
        own_ids: &HashSet::new(),
        http: &http,
    };
    for change in ["原文", "替换附件", "移除附件", "预览"] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        let mut data = json!({
            "id":"2","guild_id":"1","channel_id":"100",
            "author":{"id":"11","username":"甲"},
            "mentions":[{"id":"999","username":"小D","bot":true}],
            "content":"<@999> 十分钟后提醒我看 <#81> 的安排 https://example.com/",
            "attachments":[{"id":"7000123456","filename":"安排.txt","size":18}]
        });
        let m = convert(&data, &ctx).unwrap();
        let displayed = m.text.clone();
        assert!(e.handle_message(m, T)?);
        let r = req(e.start(100, &info(), T + 3.)?);
        let input = json!(r.payload()).to_string();
        assert!(!input.contains("<#81>") && !input.contains("7000123456"));
        match change {
            "原文" => {
                data["content"] = data["content"]
                    .as_str()
                    .unwrap()
                    .replace("<#81>", "<#82>")
                    .into()
            }
            "替换附件" => data["attachments"][0]["id"] = "7000123457".into(),
            "移除附件" => data["attachments"] = json!([]),
            _ => {
                data["embeds"] =
                    json!([{"type":"link","url":"https://example.com/","title":"新预览"}])
            }
        }
        let update = convert(&data, &ctx).unwrap();
        assert_eq!(displayed == update.text, change != "预览");
        // 只变更附件时也可能不带 edited_timestamp。旧消息曾编辑过，补预览时也可能带时间。
        e.handle_edit(update, change != "移除附件", T + 4.)?;
        let answer = output(json!([{"type":"remind","to":1,"minutes":10,"text":"看安排"}]));
        let step = e.finish(r, Ok(answer), T + 5.)?;
        if change == "预览" {
            assert!(matches!(step, Step::Send(_)) && f.db.reminder(1)?.is_some());
            let history = f.stored(100)?;
            assert!(!history.contains("<#81>") && !history.contains("7000123456"));
        } else {
            assert!(
                matches!(step, Step::Idle) && f.db.reminder(1)?.is_none(),
                "{change}"
            );
            assert!(matches!(e.start(100, &info(), T + 6.)?, Step::Request(_)));
        }
    }
    Ok(())
}

#[test]
fn unrelated_changes_never_drop_a_reply() -> Test {
    let changes: [(&str, Change); 7] = [
        ("别人清空自己的私信记忆", |e, _| {
            e.clear_dm_memory(77, T + 3.)?;
            Ok(())
        }),
        ("别的服务器关了发图", |e, _| {
            e.settings.set(Scope::Guild(2), "images", &json!(false))?;
            Ok(e.refresh_privacy(T + 3.)?)
        }),
        ("别的服务器改了频道名", |e, _| {
            Ok(e.set_place(200, place(2, "在线 128 人"), "乙服")?)
        }),
        ("本频道改了名字", |e, _| {
            Ok(e.set_place(100, place(1, "闲聊一区"), "甲服")?)
        }),
        ("别处记了一条长期记忆", |_, f| {
            f.mem.add(1, "周五晚上开黑", "chat", T + 3., None)?;
            Ok(())
        }),
        ("别人改了自己的人设卡", |_, f| {
            f.cards.put(1, 77, "乙", "是只猫", "user", T + 3.)?;
            Ok(())
        }),
        ("频道里删了一条旧消息", |e, _| {
            Ok(e.handle_delete(100, &[1])?)
        }),
    ];
    for (what, change) in changes {
        for typing in [false, true] {
            let f = Fixture::new()?;
            let mut e = f.engine()?;
            e.handle_message(msg(100, 1, "早"), T - 60.)?;
            let r = req(e.start(100, &info(), T - 60.)?);
            let step = e.finish(r, Ok(reply("早呀")), T - 58.)?;
            assert_eq!(sent(&mut e, step)?, ["早呀"]);

            e.handle_message(msg(100, 2, "在吗"), T)?;
            let r = req(e.start(100, &info(), T)?);
            if !typing {
                change(&mut e, &f)?;
            }
            let step = e.finish(r, Ok(reply("在的")), T + 4.)?;
            if typing {
                change(&mut e, &f)?;
            }
            assert_eq!(sent(&mut e, step)?, ["在的"], "{what}，打字中={typing}");
            assert_eq!(f.calls()?, 2, "{what} 不该多问一次模型");
        }
    }
    Ok(())
}

#[test]
fn fixing_a_typo_keeps_the_reply_and_updates_the_record() -> Test {
    for typing in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(100, 2, "几点集和"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let fix = |e: &mut Engine<'_>| e.handle_edit(msg(100, 2, "几点集合"), true, T + 3.);
        if !typing {
            fix(&mut e)?;
        }
        let step = e.finish(r, Ok(reply("八点")), T + 4.)?;
        if typing {
            fix(&mut e)?;
        }
        assert_eq!(sent(&mut e, step)?, ["八点"]);
        let stored = f.stored(100)?;
        assert!(stored.contains("几点集合") && !stored.contains("几点集和"));
        assert_eq!(f.calls()?, 1);
        assert!(e.pending(100).is_empty());
    }
    Ok(())
}

/// 要它办事的那句改了错字：照改过的重新问一次再办，不能嘴上说办好了其实没办。
#[test]
fn fixing_a_typo_in_a_request_asks_again_and_then_does_it() -> Test {
    for (op, fields) in [
        ("memory", json!({"op":"add","text":"周五晚上开黑"})),
        ("card", json!({"to":1,"text":"爱打游戏"})),
        ("remind", json!({"to":1,"text":"开黑","minutes":30})),
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        let done = |f: &Fixture| -> rusqlite::Result<bool> {
            Ok(match op {
                "memory" => !f.mem.entries(1)?.is_empty(),
                "card" => f.cards.get(1, 11)?.is_some(),
                _ => f.db.reminder(1)?.is_some(),
            })
        };
        let answer = |text: &str| {
            let mut act = fields.clone();
            act["type"] = json!(op);
            output(json!([act, {"type":"reply","messages":[text]}]))
        };
        e.handle_message(msg(100, 2, "记住周五晚上开嘿"), T)?;
        let r = req(e.start(100, &info(), T)?);
        e.handle_edit(msg(100, 2, "记住周五晚上开黑"), true, T + 1.)?;
        assert!(matches!(
            e.finish(r, Ok(answer("旧的")), T + 3.)?,
            Step::Idle
        ));
        assert!(!done(&f)?, "{op}");
        let r = req(e.start(100, &info(), T + 3.)?);
        let body = json!(r.payload()).to_string();
        assert!(body.contains("开黑") && !body.contains("开嘿"));
        // Discord 补上预览、重发同样的内容不算改过。
        e.handle_edit(msg(100, 2, "记住周五晚上开黑"), true, T + 4.)?;
        let step = e.finish(r, Ok(answer("办好了")), T + 5.)?;
        assert_eq!(sent(&mut e, step)?, ["办好了"], "{op}");
        assert!(done(&f)?, "{op}");
        assert_eq!(f.calls()?, 2);
        assert!(!f.stored(100)?.contains("旧的"));
    }
    Ok(())
}

#[test]
fn a_request_that_keeps_changing_ends_with_a_warning() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "记住第 0 版"), T)?;
    for turn in 1..=3 {
        let at = T + f64::from(turn) * 10.;
        let r = req(e.start(100, &info(), at)?);
        e.handle_edit(msg(100, 2, &format!("记住第 {turn} 版")), true, at + 1.)?;
        let old = json!([{"type":"memory","op":"add","text":format!("第 {} 版", turn - 1)},
            {"type":"reply","messages":["记住了"]}]);
        let step = e.finish(r, Ok(output(old)), at + 2.)?;
        if turn < 3 {
            assert!(matches!(step, Step::Idle));
            continue;
        }
        let Step::Send(mut out) = step else {
            panic!("也要让他知道")
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::React { message_id: 2, emoji }) if emoji == "⚠️"
        ));
    }
    assert!(f.mem.entries(1)?.is_empty());
    Ok(())
}

/// 改成不叫它了，就是不要它办了：不办，也不用再回。
#[test]
fn taking_the_mention_out_of_a_request_cancels_it() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "记住周五开黑"), T)?;
    let r = req(e.start(100, &info(), T)?);
    let mut update = msg(100, 2, "算了");
    update.mentions_bot = false;
    e.handle_edit(update, true, T + 1.)?;
    let old = json!([{"type":"memory","op":"add","text":"周五开黑"},{"type":"reply","messages":["记住了"]}]);
    assert!(matches!(e.finish(r, Ok(output(old)), T + 2.)?, Step::Idle));
    assert!(matches!(e.start(100, &info(), T + 3.)?, Step::Idle));
    assert!(f.mem.entries(1)?.is_empty());
    assert_eq!(f.calls()?, 1);
    Ok(())
}

/// 两个人同时叫它，其中一个删了自己的话：要记的事分不清是谁说的，只拿剩下那个人的重新问。
#[test]
fn a_memory_is_checked_again_when_one_of_two_callers_deletes_the_request() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "记住我周五请假"), T)?;
    let other = IncomingMessage {
        author_id: 22,
        author_name: "乙".into(),
        ..msg(100, 3, "记住周六开黑")
    };
    e.handle_message(other, T)?;
    let r = req(e.start(100, &info(), T)?);
    e.handle_delete(100, &[2])?;
    let add = |text: &str| json!({"type":"memory","op":"add","text":text});
    let say = json!({"type":"reply","messages":["都记住了"]});
    let both = json!([add("甲周五请假"), add("周六开黑"), say]);
    assert!(matches!(e.finish(r, Ok(output(both)), T + 2.)?, Step::Idle));
    assert!(f.mem.entries(1)?.is_empty());
    let r = req(e.start(100, &info(), T + 3.)?);
    assert!(!json!(r.payload()).to_string().contains("请假"));
    let step = e.finish(r, Ok(output(json!([add("周六开黑"), say]))), T + 5.)?;
    assert_eq!(sent(&mut e, step)?, ["都记住了"]);
    let saved = f.mem.entries(1)?;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].text, "周六开黑");
    Ok(())
}

#[test]
fn deleting_the_question_skips_only_its_answer() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "一问"), T)?;
    e.handle_message(msg(100, 3, "二问"), T + 1.)?;
    let r = req(e.start(100, &info(), T + 1.)?);
    e.handle_delete(100, &[2])?;
    let both = output(json!([
        {"type":"reply","to":1,"messages":["答一"]},
        {"type":"reply","to":2,"messages":["答二"]}
    ]));
    let step = e.finish(r, Ok(both), T + 4.)?;
    assert_eq!(sent(&mut e, step)?, ["答二"]);
    let stored = f.stored(100)?;
    assert!(!stored.contains("一问") && stored.contains("二问"));
    assert_eq!(f.calls()?, 1);
    Ok(())
}

#[test]
fn another_bot_editing_its_message_does_not_buy_more_requests() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let bot = IncomingMessage {
        author_id: 555,
        author_name: "音乐机器人".into(),
        is_bot: true,
        mentions_bot: false,
        ..msg(100, 1, "▶ 0:05")
    };
    e.handle_message(bot.clone(), T)?;
    e.handle_message(msg(100, 2, "在吗"), T + 1.)?;
    let r = req(e.start(100, &info(), T + 1.)?);
    for i in 1..4 {
        let at = T + 1. + f64::from(i) * 5.;
        let edit = IncomingMessage {
            text: format!("▶ 0:{:02}", 5 + i * 5),
            ..bot.clone()
        };
        e.handle_edit(edit, true, at)?;
        assert!(matches!(e.start(100, &info(), at)?, Step::Idle));
    }
    let step = e.finish(r, Ok(reply("在的")), T + 20.)?;
    assert_eq!(sent(&mut e, step)?, ["在的"]);
    assert_eq!(f.calls()?, 1);
    Ok(())
}

#[test]
fn a_relevant_change_asks_again_and_finally_admits_failure() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "搜一下"), T)?;
    let mut on = true;
    // 每次等模型的时候，管理员都改了本频道生效的设置。
    for turn in 0..3 {
        let at = T + f64::from(turn) * 10.;
        let r = req(e.start(100, &info(), at)?);
        on = !on;
        e.settings.set(Scope::Guild(1), "web_search", &json!(on))?;
        let step = e.finish(r, Ok(reply("照旧设置写的")), at + 3.)?;
        if turn < 2 {
            assert!(matches!(step, Step::Idle));
            assert_eq!(e.pending(100).len(), 1, "点名要留着");
            continue;
        }
        let Step::Send(mut out) = step else {
            panic!("重来几次还不行，也要让他知道")
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::React { message_id: 2, emoji }) if emoji == "⚠️"
        ));
        e.acknowledge(&mut out, true)?;
    }
    assert!(matches!(e.start(100, &info(), T + 60.)?, Step::Idle));
    assert!(f.db.record_turns(100)?.is_empty());

    // 之后的点名重新计数，设置稳定以后照常回答。
    e.handle_message(msg(100, 3, "再搜一下"), T + 70.)?;
    let r = req(e.start(100, &info(), T + 70.)?);
    e.settings.set(Scope::Guild(1), "web_search", &json!(!on))?;
    assert!(matches!(
        e.finish(r, Ok(reply("旧的")), T + 73.)?,
        Step::Idle
    ));
    let r = req(e.start(100, &info(), T + 75.)?);
    let step = e.finish(r, Ok(reply("新的")), T + 78.)?;
    assert_eq!(sent(&mut e, step)?, ["新的"]);
    Ok(())
}

#[test]
fn moving_a_channel_keeps_the_answer_already_being_written() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let moved = ChannelPlace {
        category_id: Some(9),
        ..place(1, "闲聊")
    };
    e.handle_message(msg(100, 2, "在吗"), T)?;
    let r = req(e.start(100, &info(), T)?);
    e.set_place(100, moved.clone(), "甲服")?;
    let step = e.finish(r, Ok(reply("在的")), T + 3.)?;
    e.set_place(100, place(1, "闲聊"), "甲服")?;
    assert_eq!(sent(&mut e, step)?, ["在的"]);

    // 移进禁用的分类就不能再说话。
    e.settings
        .set(Scope::Category(9), "enabled", &json!(false))?;
    e.handle_message(msg(100, 3, "还在吗"), T + 30.)?;
    let r = req(e.start(100, &info(), T + 30.)?);
    e.set_place(100, moved, "甲服")?;
    let step = e.finish(r, Ok(reply("不该发")), T + 33.)?;
    assert!(sent(&mut e, step)?.is_empty());
    assert!(e.pending(100).is_empty());
    Ok(())
}

fn queued(f: &Fixture) -> rusqlite::Result<Engine<'_>> {
    let mut e = f.engine()?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1.))
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    for i in 1..5 {
        let at = T + i as f64 * 60.;
        e.handle_message(msg(100, i, &format!("第{i}句话")), at)?;
        let r = req(e.start(100, &info(), at)?);
        let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
        sent(&mut e, step)?;
    }
    f.db.record_usage(&UsageRecord {
        ts: T,
        day: DAY,
        guild_id: 1,
        channel_id: 100,
        kind: "mention",
        outcome: "reply",
        tokens: Usage::default(),
        cost: 1.99,
    })?;
    // 压缩用到 2 倍预算为止，整理要等明天。
    let summary = e
        .maintain(100, &info(), Mode::Force, T + 602.)?
        .expect("没有压缩");
    let done = Completion {
        content: "旧摘要".into(),
        usage: Usage {
            output: 200_000,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(e.finish_maintenance(summary, Ok(done), T + 603.)?.is_none());
    Ok(e)
}

#[test]
fn compacted_words_survive_deletions_and_renames() -> Test {
    for (what, change) in [
        ("别的机器人删了自己的消息", 0),
        ("频道改名", 1),
        ("暂时断线", 2),
        ("删了其中一条", 3),
        ("改了其中一条", 4),
        ("和别的服务器连成一组", 5),
        ("和别的频道连通", 6),
        ("连通以后又断开", 7),
    ] {
        let f = Fixture::new()?;
        let mut e = queued(&f)?;
        match change {
            0 => e.handle_delete(100, &[999_999])?,
            1 => e.set_place(100, place(1, "闲聊一区"), "甲服")?,
            2 => {
                e.suspend(100);
                e.handle_message(
                    IncomingMessage {
                        mentions_bot: false,
                        ..msg(100, 60, "回来了")
                    },
                    T + 900.,
                )?;
            }
            3 => e.handle_delete(100, &[1])?,
            4 => e.handle_edit(msg(100, 1, "改掉的话"), true, T + 700.)?,
            5 => drop(e.link_guilds(1, 2, T + 700.)?),
            _ => {
                e.link_channels(100, 200, T + 700.)?;
                if change == 7 {
                    e.unlink_channel(100, T + 800.)?;
                }
            }
        }
        let next = e
            .maintain(100, &info(), Mode::Due, T + 86400.)?
            .unwrap_or_else(|| panic!("{what} 以后，压缩掉的话没人整理了"));
        let text = json!(next.payload()).to_string();
        assert!(text.contains("第2句话"), "{what}");
        assert_eq!(text.contains("第1句话"), !matches!(change, 3 | 4), "{what}");
    }
    Ok(())
}

const PART: usize = 1950;
fn story(parts: usize) -> String {
    let texts: Vec<_> = ["甲", "乙", "丙", "丁", "戊"][..parts]
        .iter()
        .map(|c| c.repeat(PART))
        .collect();
    json!({"actions":[{"type":"reply","messages":texts}]}).to_string()
}
fn cut_off(text: &str, keep: usize) -> Completion {
    Completion {
        content: text.chars().take(keep).collect(),
        finish_reason: Some("length".into()),
        usage: Usage {
            prompt_tokens: 100,
            miss: 100,
            output: 2000,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn cap(r: &Request<'_>) -> (Value, Value) {
    let p = json!(r.payload());
    (p["thinking"]["type"].clone(), p["max_tokens"].clone())
}

#[test]
fn a_cut_off_reply_gets_more_room_then_sends_what_was_finished() -> Test {
    let full = story(3);
    for thinking in ["off", "high"] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.settings
            .set(Scope::Guild(1), "mention_thinking", &json!(thinking))?;
        e.handle_message(msg(100, 2, "讲个很长的故事"), T)?;
        let first = req(e.start(100, &info(), T)?);
        let expected = if thinking == "off" { 2000 } else { 6000 };
        assert_eq!(cap(&first).1, expected);
        let retry = req(e.finish(first, Ok(cut_off(&full, 3300)), T + 5.)?);
        assert_eq!(cap(&retry), (json!("disabled"), json!(6000)));
        // 第三段写到一半又被截断：前两段照发，记录里也只有这两段。
        let total = full.chars().count();
        let step = e.finish(retry, Ok(cut_off(&full, total - 500)), T + 9.)?;
        let texts = sent(&mut e, step)?;
        assert_eq!(texts, ["甲".repeat(PART), "乙".repeat(PART)]);
        assert!(!f.stored(100)?.contains('丙'));
        assert_eq!(f.calls()?, 2);
    }
    Ok(())
}

#[test]
fn a_reply_cut_inside_its_first_message_sends_nothing() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 2, "讲个很长的故事"), T)?;
    let first = req(e.start(100, &info(), T)?);
    let retry = req(e.finish(first, Ok(cut_off(&story(1), 600)), T + 5.)?);
    let step = e.finish(retry, Ok(cut_off(&story(1), 600)), T + 9.)?;
    assert!(sent(&mut e, step)?.is_empty());
    Ok(())
}

/// 没按格式写的一大段话，两次都太长：写出来的照发，不能一声不吭。
#[test]
fn a_plain_text_answer_cut_off_twice_is_still_sent() -> Test {
    let story = "从前有座山[笑]，山里有座庙。".repeat(150);
    for text in [
        story.as_str(),
        "说明 {\"type\":\"persona\",\"text\":\"新的\"}",
        "[\"半句",
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(100, 2, "讲个很长的故事"), T)?;
        let first = req(e.start(100, &info(), T)?);
        let cut = || Ok(cut_off(text, usize::MAX));
        let retry = req(e.finish(first, cut(), T + 5.)?);
        let step = e.finish(retry, cut(), T + 9.)?;
        let texts = sent(&mut e, step)?;
        if text == story {
            assert!(texts.len() > 1);
            assert_eq!(texts.concat(), story);
        } else {
            assert!(texts.is_empty(), "残缺的指令不能当成话发出去：{texts:?}");
        }
    }
    Ok(())
}

/// 提醒别人：以前在这个频道说过话的、有人设卡的都认得，不只认这一轮里出现过的。
#[test]
fn a_reminder_can_name_someone_who_spoke_earlier_or_has_a_card() -> Test {
    let f = Fixture::new()?;
    f.cards.put(1, 33, "丙", "爱迟到", "user", T - 9000.)?;
    {
        let mut e = f.engine()?;
        let other = IncomingMessage {
            author_id: 22,
            author_name: "乙".into(),
            ..msg(100, 1, "晚点说")
        };
        e.handle_message(other, T - 5000.)?;
        let r = req(e.start(100, &info(), T - 5000.)?);
        let step = e.finish(r, Ok(reply("好")), T - 4999.)?;
        sent(&mut e, step)?;
    }
    for (mid, name, uid) in [(2, "乙", 22), (3, "丙", 33)] {
        let mut e = f.engine()?;
        e.handle_message(msg(100, mid, "提醒他交表"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let remind = output(json!([
            {"type":"remind","who":[name],"text":"交表","minutes":10}
        ]));
        let Step::Send(mut out) = e.finish(r, Ok(remind), T + 1.)? else {
            panic!("没有确认卡")
        };
        let Some(Outgoing::Card { text, confirm }) = e.next_send(&mut out)? else {
            panic!("没有确认卡")
        };
        let id = confirm.unwrap_or_else(|| panic!("没设成：{text}"));
        assert_eq!(f.db.reminder(id)?.unwrap().targets, [(uid, name.into())]);
    }
    Ok(())
}

#[test]
fn deleting_after_a_part_was_sent_keeps_it_and_the_other_callers_reply() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 41, "一问"), T)?;
    let other = IncomingMessage {
        author_id: 22,
        author_name: "乙".into(),
        ..msg(100, 42, "二问")
    };
    e.handle_message(other, T + 1.)?;
    let r = req(e.start(100, &info(), T + 1.)?);
    let both = output(json!([
        {"type":"reply","to":1,"messages":["同一句答复","同一句答复","不该发出的尾句"]},
        {"type":"reply","to":2,"messages":["同一句答复","给乙的尾句"]}
    ]));
    let Step::Send(mut out) = e.finish(r, Ok(both), T + 2.)? else {
        panic!("没有生成回复")
    };
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text {
            reply_to: Some(41),
            ..
        })
    ));
    e.acknowledge(&mut out, true)?;
    e.handle_delete(100, &[41])?;
    assert_eq!(sent(&mut e, Step::Send(out))?, ["同一句答复", "给乙的尾句"]);
    let stored = f.stored(100)?;
    assert_eq!(stored.matches("同一句答复").count(), 2);
    assert!(stored.contains("给乙的尾句") && !stored.contains("不该发出的尾句"));
    Ok(())
}

/// Discord 不保证提及名单的顺序。只补了预览、顺序不一样，不算改过。
#[test]
fn a_reordered_mention_list_is_not_an_edit() -> Test {
    for (now, asked_again) in [([33, 22], false), ([33, 44], true)] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        let named = |ids: [u64; 2]| ids.map(|id| (id, format!("群友{id}"))).to_vec();
        let mut m = msg(100, 2, "十分钟后提醒大家看 https://example.com/");
        m.mentioned = named([22, 33]);
        e.handle_message(m.clone(), T)?;
        let r = req(e.start(100, &info(), T)?);
        m.mentioned = named(now);
        e.handle_edit(m, false, T + 1.)?;
        let order = json!([{"type":"remind","text":"看链接","minutes":10}]);
        let step = e.finish(r, Ok(output(order)), T + 2.)?;
        assert_eq!(matches!(step, Step::Idle), asked_again);
        assert_eq!(f.db.reminder(1)?.is_none(), asked_again);
    }
    Ok(())
}

/// 发链接时 Discord 的预览晚一两秒才到，写在正文里的标题和说明也要给它看。
#[test]
fn a_late_link_preview_is_shown_and_never_restarts_the_round() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let address = "https://example.org/a";
    let mut link = IncomingMessage {
        mentions_bot: false,
        authored_text: Some(address.into()),
        ..msg(100, 1, address)
    };
    e.handle_message(link.clone(), T)?;
    link.text = format!("{address}\n（预览：新书预售）");
    e.handle_edit(link.clone(), false, T + 1.)?;
    e.handle_message(msg(100, 2, "这个讲什么"), T + 2.)?;
    let r = req(e.start(100, &info(), T + 2.)?);
    assert!(json!(r.payload()).to_string().contains("新书预售"));
    link.text = format!("{address}\n（预览：新书预售，限时）");
    e.handle_edit(link, false, T + 3.)?;
    let step = e.finish(r, Ok(reply("讲新书的")), T + 4.)?;
    assert_eq!(sent(&mut e, step)?, ["讲新书的"]);
    assert_eq!(f.calls()?, 1);
    Ok(())
}

/// 它可以选择不说话。给不出能用的内容时，叫它的人要看得到 ⚠️。
#[test]
fn an_unusable_answer_is_flagged_but_silence_is_respected() -> Test {
    let unknown = r#"{"actions":[{"kind":"reply","messages":["在的"]}]}"#;
    let note = r#"{"actions":[{"type":"memory","op":"add","text":"周五开黑"}]}"#;
    for (content, flagged) in [
        ("", true),
        (unknown, true),
        (note, true),
        (r#"{"actions":[]}"#, false),
        (r#"{"type":"pass"}"#, false),
    ] {
        let mut f = Fixture::new()?;
        // 长期记忆已经满了，记不进去。
        f.cfg.engine.memory_max_entries = 0;
        let mut e = f.engine()?;
        e.handle_message(msg(100, 1, "在吗"), T)?;
        let mut step = e.start(100, &info(), T)?;
        for i in 1..=3 {
            let Step::Request(r) = step else { break };
            let empty = Completion {
                content: content.into(),
                ..Default::default()
            };
            step = e.finish(r, Ok(empty), T + f64::from(i))?;
        }
        assert!(matches!(step, Step::Idle));
        let marks = e.take_marks();
        assert_eq!(marks.len(), usize::from(flagged), "{content}");
        if flagged {
            assert_eq!(marks, [(100, 1, "⚠️")]);
        }
    }
    Ok(())
}

/// 这里关着的时候改的话，记录也要跟着改。连通的共用记录不带新内容，当成删了。
#[test]
fn edits_made_while_a_channel_is_closed_still_reach_the_record() -> Test {
    for linked in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        if linked {
            e.link_channels(100, 200, T - 9.)?;
        }
        let key = if linked { -1 } else { 100 };
        e.handle_message(msg(100, 1, "原来的说法"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let step = e.finish(r, Ok(reply("好")), T + 1.)?;
        sent(&mut e, step)?;
        e.settings
            .set(Scope::Channel(100), "enabled", &json!(false))?;
        // 只补了预览，或者被置顶，不算改过。
        e.handle_edit(msg(100, 1, "原来的说法"), false, T + 5.)?;
        assert!(f.stored(key)?.contains("原来的说法"));
        e.handle_edit(msg(100, 1, "改过的说法"), true, T + 10.)?;
        let text = f.stored(key)?;
        assert!(!text.contains("原来的说法"), "{text}");
        assert_eq!(text.contains("改过的说法"), !linked, "{text}");
        assert!(matches!(e.start(100, &info(), T + 11.)?, Step::Idle));
    }
    Ok(())
}

/// 连通期间压缩出来、还没整理的话，断开以后跟着原来的频道走。
#[test]
fn compacted_words_follow_their_channel_after_it_is_unlinked() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1.))?;
    e.link_channels(100, 200, T - 9.)?;
    for i in 1..6 {
        let at = T + i as f64 * 60.;
        let (channel, text) = if i == 3 {
            (200, "乙服说的话".to_owned())
        } else {
            (100, format!("第{i}句话"))
        };
        e.handle_message(msg(channel, i, &text), at)?;
        let r = req(e.start(channel, &info(), at)?);
        let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
        sent(&mut e, step)?;
    }
    f.db.record_usage(&UsageRecord {
        ts: T,
        day: DAY,
        guild_id: 1,
        channel_id: 100,
        kind: "mention",
        outcome: "reply",
        tokens: Usage::default(),
        cost: 1.99,
    })?;
    let summary = e.maintain(100, &info(), Mode::Force, T + 602.)?.unwrap();
    let done = Completion {
        content: "旧摘要".into(),
        usage: Usage {
            output: 200_000,
            ..Default::default()
        },
        ..Default::default()
    };
    drop(e.finish_maintenance(summary, Ok(done), T + 603.)?);
    e.unlink_channel(100, T + 700.)?;
    // 组只有两个频道，断开就散了：两边各自的那部分都要有人整理。
    for (channel, own, other) in [
        (100, "第1句话", "乙服说的话"),
        (200, "乙服说的话", "第1句话"),
    ] {
        let next = e
            .maintain(channel, &info(), Mode::Due, T + 86400.)?
            .unwrap_or_else(|| panic!("{channel} 压缩掉的话没人整理了"));
        let text = json!(next.payload()).to_string();
        assert!(text.contains(own) && !text.contains(other), "{text}");
    }
    Ok(())
}

/// 连通以后两份记录各编各的号。翻别的频道时，同一个编号不能认成同一条消息。
#[test]
fn recalled_lines_are_tied_to_the_message_they_really_came_from() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.settings
        .set(Scope::Guild(1), "share_memory", &json!(true))?;
    let say = |e: &mut Engine<'_>, mid, text, at| -> Test {
        e.handle_message(msg(100, mid, text), at)?;
        let r = req(e.start(100, &info(), at)?);
        let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
        sent(e, step)?;
        Ok(())
    };
    say(&mut e, 1, "暗号是紫荆花园", T)?;
    e.link_channels(100, 200, T + 60.)?;
    say(&mut e, 2, "集合改到了北门", T + 120.)?;
    e.handle_message(msg(300, 3, "闲聊那边说了什么"), T + 180.)?;
    let r = req(e.start(300, &info(), T + 180.)?);
    let look = output(json!([{"type":"recall","channel":"闲聊"}]));
    let r = req(e.finish(r, Ok(look), T + 181.)?);
    let step = e.finish(r, Ok(reply("看到了")), T + 182.)?;
    sent(&mut e, step)?;
    let kept = f.stored(300)?;
    assert!(kept.contains("紫荆花园") && kept.contains("北门"));
    e.handle_delete(100, &[1])?;
    let kept = f.stored(300)?;
    assert!(
        !kept.contains("紫荆花园") && kept.contains("北门"),
        "{kept}"
    );
    e.handle_delete(100, &[2])?;
    assert!(!f.stored(300)?.contains("北门"));
    Ok(())
}

/// 很早的一条先改了字，它正带着“改成了什么”在回答时，这条又删了：答完以后记录里也不能留下。
#[test]
fn an_old_edit_does_not_survive_a_deletion_during_the_answer() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let mut at = T;
    for i in 1..=12 {
        e.handle_message(msg(100, i, &format!("第{i}句话")), at)?;
        let r = req(e.start(100, &info(), at)?);
        let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
        sent(&mut e, step)?;
        at += 60.;
    }
    e.handle_edit(msg(100, 1, "暗号是紫荆花园"), true, at)?;
    e.handle_message(msg(100, 20, "刚才说到哪了"), at + 1.)?;
    let r = req(e.start(100, &info(), at + 1.)?);
    assert!(json!(r.payload()).to_string().contains("紫荆花园"));
    e.handle_delete(100, &[1])?;
    let step = e.finish(r, Ok(reply("说到第十二句")), at + 2.)?;
    assert_eq!(sent(&mut e, step)?, ["说到第十二句"]);
    let kept = f.stored(100)?;
    assert!(
        !kept.contains("紫荆花园") && kept.contains("刚才说到哪了"),
        "{kept}"
    );
    Ok(())
}

/// 清空记忆只清记录。还没答的点名照新的记录回答，照旧记录写出来的回答不要，正在发的照常发完。
#[test]
fn clearing_memory_keeps_waiting_questions_and_replies_being_sent() -> Test {
    for linked in [false, true] {
        // 正在等模型。
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        if linked {
            e.link_channels(100, 200, T - 9.)?;
        }
        e.handle_message(msg(100, 1, "旧话题"), T - 5.)?;
        let r = req(e.start(100, &info(), T - 5.)?);
        let step = e.finish(r, Ok(reply("嗯")), T - 4.)?;
        sent(&mut e, step)?;
        e.handle_message(msg(100, 2, "一问"), T)?;
        let r = req(e.start(100, &info(), T)?);
        e.handle_message(msg(100, 3, "二问"), T + 1.)?;
        e.reset_linked(100)?;
        let step = e.finish(r, Ok(reply("照旧记录答的")), T + 2.)?;
        assert!(sent(&mut e, step)?.is_empty());
        let r = req(e.start(100, &info(), T + 3.)?);
        let asked = json!(r.payload()).to_string();
        assert!(asked.contains("一问") && asked.contains("二问"));
        assert!(!asked.contains("旧话题"));
        // 正在发。
        let step = e.finish(r, Ok(reply("都看到了")), T + 4.)?;
        e.reset_linked(100)?;
        assert_eq!(sent(&mut e, step)?, ["都看到了"]);
        assert!(matches!(e.start(100, &info(), T + 5.)?, Step::Idle));
    }
    Ok(())
}

/// 回复已经写好、正在发，管理员这时连服务器组、换设置，或者连通的另一边清空了记忆，都要发完。
#[test]
fn nothing_an_admin_does_cuts_a_reply_that_is_being_sent() -> Test {
    let changes: [Change; 4] = [
        |e, _| {
            e.link_guilds(1, 2, T + 2.)?;
            Ok(())
        },
        |e, _| {
            e.reset_linked(200)?;
            Ok(())
        },
        |e, _| {
            e.settings
                .set(Scope::Guild(1), "cross_server", &json!(true))?;
            e.refresh_privacy(T + 2.)?;
            Ok(())
        },
        |e, _| {
            e.set_place(200, place(2, "大厅二区"), "乙服")?;
            Ok(())
        },
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.link_channels(100, 200, T - 9.)?;
        e.handle_message(msg(100, 1, "在吗"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let step = e.finish(r, Ok(reply("在的")), T + 1.)?;
        change(&mut e, &f)?;
        assert_eq!(sent(&mut e, step)?, ["在的"], "第 {i} 种");
        assert_eq!(f.calls()?, 1, "第 {i} 种");
    }
    Ok(())
}

/// 两个人叫它，回话没写回给谁，默认跟着最后一个人。他撤回了就改跟前一个人，不能一起不说。
#[test]
fn a_reply_to_everyone_survives_when_the_last_caller_deletes() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(100, 1, "周六几点集合"), T)?;
    let other = IncomingMessage {
        author_id: 12,
        author_name: "乙".into(),
        ..msg(100, 2, "我也想知道")
    };
    e.handle_message(other, T + 1.)?;
    let r = req(e.start(100, &info(), T + 1.)?);
    let step = e.finish(r, Ok(reply("九点")), T + 2.)?;
    e.handle_delete(100, &[2])?;
    let Step::Send(mut out) = step else {
        panic!("没有回话")
    };
    let Some(Outgoing::Text { text, reply_to, .. }) = e.next_send(&mut out)? else {
        panic!("一起不说了")
    };
    assert_eq!(text, "九点");
    assert_ne!(reply_to, Some(2));
    Ok(())
}

/// 很早的消息改了字，平时等下一轮再告诉它。频道关着、或者要断开连通时等不到了，直接改进记录。
#[test]
fn an_old_edit_is_written_down_when_there_is_no_next_round() -> Test {
    for closed in [true, false] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        if !closed {
            e.link_channels(100, 200, T - 9.)?;
            e.link_channels(300, 100, T - 8.)?;
        }
        for i in 1..=12 {
            let at = T + i as f64 * 60.;
            e.handle_message(msg(100, i, &format!("第{i}句话")), at)?;
            let r = req(e.start(100, &info(), at)?);
            let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
            sent(&mut e, step)?;
        }
        let at = T + 900.;
        if closed {
            e.settings
                .set(Scope::Channel(100), "enabled", &json!(false))?;
        }
        e.handle_edit(msg(100, 1, "改过的说法"), true, at)?;
        drop(e.start(100, &info(), at + 1.)?);
        let key = if closed {
            100
        } else {
            let chat = IncomingMessage {
                mentions_bot: false,
                ..msg(100, 40, "随口说一句")
            };
            e.handle_message(chat, at + 2.)?;
            e.unlink_channel(100, at + 3.)?;
            -1
        };
        let kept = f.stored(key)?;
        assert!(kept.contains("改过的说法"), "{kept}");
        assert!(!kept.contains("第1句话"), "{kept}");
        // 还没问过模型的闲聊不能混进组里的记录。
        assert!(!kept.contains("随口说一句"), "{kept}");
        assert!(f.stored(100)?.contains("改过的说法"));
    }
    Ok(())
}

/// 很早的消息改了字，还没来得及告诉它，频道就被关掉了：重新打开以后看到的也是改过的。
#[test]
fn an_edit_waiting_to_be_told_survives_closing_the_channel() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    for i in 1..=12 {
        let at = T + i as f64 * 60.;
        e.handle_message(msg(100, i, &format!("第{i}句话")), at)?;
        let r = req(e.start(100, &info(), at)?);
        let step = e.finish(r, Ok(reply("嗯")), at + 1.)?;
        sent(&mut e, step)?;
    }
    e.handle_edit(msg(100, 1, "改过的说法"), true, T + 900.)?;
    e.settings
        .set(Scope::Channel(100), "enabled", &json!(false))?;
    assert!(matches!(e.start(100, &info(), T + 901.)?, Step::Idle));
    let kept = f.stored(100)?;
    assert!(
        kept.contains("改过的说法") && !kept.contains("第1句话"),
        "{kept}"
    );
    Ok(())
}
