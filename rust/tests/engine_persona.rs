//! 主人在聊天里改人设，场景和 tests/test_persona_emoji.py 一致。
use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outgoing, Request, Step, tools::Services},
    files::Parser,
    models::{ChannelInfo, Completion, FileAttachment, IncomingMessage},
    net::{FetchError, Http},
    prompts::{
        DEFAULT_PERSONA, PERSONA_CARD, PERSONA_MAX_CHARS, PERSONA_NO_ASKER, PERSONA_NO_HISTORY,
        PERSONA_NO_TEXT, PERSONA_UNCHANGED,
    },
    settings::Scope,
    store::{CardStore, MemoryStore, Store},
};
use serde_json::{Value, json};
use std::sync::Arc;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const OWNER: u64 = 99;
const NEW: &str = "你是这里的损友，说话毒舌，但不伤人。";

/// 哪里改的、改之前、改之后、原话。
type Change = (String, Option<String>, Option<String>, String);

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
        Engine::new(&self.db, &self.cfg, Some(OWNER))?.with_memory(&self.cards, &self.mem, T)
    }
    fn history(&self) -> rusqlite::Result<Vec<Change>> {
        self.db
            .connection()
            .prepare("SELECT via,old,new,request FROM persona_history ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
    }
}
fn msg(mid: u64, author: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        message_id: mid,
        guild_id: 1,
        channel_id: 100,
        author_id: author,
        author_name: if author == OWNER { "阿凯" } else { "小雨" }.into(),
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
fn done(actions: Value) -> Completion {
    Completion {
        content: json!({ "actions": actions }).to_string(),
        ..Default::default()
    }
}
fn change(to: i32, text: &str) -> Value {
    json!([{"type":"persona","to":to,"text":text}])
}
fn say(text: &str) -> Value {
    json!([{"type":"reply","messages":[text]}])
}
fn req(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(r) = step else {
        panic!("没有再问模型")
    };
    r
}
fn body(r: &Request<'_>) -> String {
    json!(r.payload())["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            m["content"]
                .as_str()
                .map_or_else(|| m["content"].to_string(), str::to_owned)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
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
/// 一条消息、模型先要改人设：返回第二次问它的全文，以及在哪条消息上加了记号。
fn turn(
    e: &mut Engine<'_>,
    at: f64,
    message: IncomingMessage,
    first: Value,
) -> Result<(String, Vec<u64>), Box<dyn std::error::Error>> {
    e.handle_message(message, at)?;
    let r = req(e.start(100, &info(), at)?);
    let second = req(e.finish(r, Ok(done(first)), at + 1.)?);
    let marks = e.take_marks();
    assert!(marks.iter().all(|m| m.0 == 100 && m.2 == "📝"));
    let text = body(&second);
    let step = e.finish(second, Ok(done(say("好"))), at + 2.)?;
    assert_eq!(sent(e, step)?, ["好"]);
    Ok((text, marks.iter().map(|m| m.1).collect()))
}
fn persona(e: &Engine<'_>, scope: Scope) -> Option<String> {
    let own = e.settings.overrides(scope);
    own.get("persona")
        .map(|v| v.as_str().unwrap_or_default().into())
}

#[test]
fn owner_changes_the_persona_and_the_next_round_uses_it() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "以后说话毒舌一点"), T)?;
    let r = req(e.start(100, &info(), T)?);
    assert!(body(&r).contains("#1 阿凯 〔dsowner〕：以后说话毒舌一点 〔@你〕"));
    assert_eq!(json!(r.payload())["max_tokens"], 6000);
    let mixed = json!([
        {"type":"persona","to":1,"text":format!("<人设>\n{NEW}\n</人设>")},
        {"type":"reply","messages":["改好了"]}
    ]);
    let second = req(e.finish(r, Ok(done(mixed)), T + 1.)?);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    assert_eq!(e.take_marks(), [(100, 501, "📝")]);
    let text = body(&second);
    assert!(text.contains("人设已经按 #1 的要求改好了（全服务器），下一轮开始生效"));
    assert!(!text.contains("改好了\"]"), "没改完之前说的话不算数");
    let step = e.finish(second, Ok(done(say("行，以后嘴下不留情"))), T + 2.)?;
    assert_eq!(sent(&mut e, step)?, ["行，以后嘴下不留情"]);
    assert_eq!(f.db.record_turns(100)?.len(), 4);

    e.handle_message(msg(502, 11, "在吗"), T + 30.)?;
    let next = req(e.start(100, &info(), T + 30.)?);
    assert!(body(&next).contains(&format!("<人设>\n{NEW}\n</人设>")));
    assert_eq!(json!(next.payload())["max_tokens"], 2000);
    Ok(())
}

#[test]
fn only_the_owner_calling_it_in_this_round_can_change_it() -> Test {
    // 别人要改、照着主人随口一句要改、没写是哪条、没有配置主人。
    for case in 0..5 {
        let f = Fixture::new()?;
        let mut e = if case == 4 {
            Engine::new(&f.db, &f.cfg, None)?
        } else {
            f.engine()?
        };
        let mut to = json!(1);
        let mut expected = "没改人设：#1 不是 dsowner 这一次叫你的消息";
        match case {
            0 => {}
            1 | 2 => {
                let mut casual = msg(500, OWNER, "好啊");
                casual.mentions_bot = false;
                e.handle_message(casual, T)?;
                if case == 2 {
                    to = Value::Null;
                    expected = PERSONA_NO_ASKER;
                }
            }
            // 主人和别人同时叫它，又没写是哪条：不猜。
            3 => {
                e.handle_message(msg(500, OWNER, "早"), T)?;
                to = Value::Null;
                expected = PERSONA_NO_ASKER;
            }
            _ => expected = "没改人设：#1 不是",
        }
        let author = if case == 4 { OWNER } else { 11 };
        let first = json!([{"type":"persona","to":to,"text":NEW}]);
        let (text, marks) = turn(&mut e, T + 1., msg(501, author, "人设改成猫娘"), first)?;
        assert!(text.contains(expected), "{case}：{text}");
        assert!(marks.is_empty() && persona(&e, Scope::Guild(1)).is_none());
        assert!(f.history()?.is_empty());
    }
    Ok(())
}

#[test]
fn it_never_changes_the_persona_when_nobody_called() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let mut casual = msg(501, OWNER, "要是小D毒舌一点就好了");
    casual.mentions_bot = false;
    e.handle_message(casual, T)?;
    let mut e = e.with_roll(|| 0.);
    let r = req(e.start(100, &info(), T + 60.)?);
    let step = e.finish(r, Ok(done(change(1, NEW))), T + 61.)?;
    assert!(sent(&mut e, step)?.is_empty());
    assert!(persona(&e, Scope::Guild(1)).is_none());
    // 没办的动作也不能写进记录，免得它以为改过了。
    assert!(!f.db.record_turns(100)?[1].content.to_string().contains(NEW));
    Ok(())
}

#[test]
fn it_changes_the_level_that_supplies_the_persona() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let own = json!([{"type":"persona","to":1,"text":NEW,"scope":"channel"}]);
    let (text, _) = turn(&mut e, T, msg(501, OWNER, "这个频道里你毒舌一点"), own)?;
    assert!(text.contains("改好了（这个频道）"));
    assert_eq!(persona(&e, Scope::Channel(100)).as_deref(), Some(NEW));
    assert!(persona(&e, Scope::Guild(1)).is_none());

    // 指明全服务器，但这里用的是频道自己的：不改，免得把这一份抄过去。
    let all = json!([{"type":"persona","to":2,"text":"全服毒舌","scope":"server"}]);
    let (text, marks) = turn(&mut e, T + 30., msg(502, OWNER, "全服务器都毒舌"), all)?;
    assert!(text.contains("没改人设：这个频道单独设了人设"), "{text}");
    assert!(marks.is_empty() && persona(&e, Scope::Guild(1)).is_none());

    // 不写范围就是这里现在用的那份，清空即沿用上一级。
    let (text, _) = turn(&mut e, T + 60., msg(503, OWNER, "改回来"), change(3, ""))?;
    assert!(text.contains("让这个频道改回沿用上一级的人设"), "{text}");
    assert!(persona(&e, Scope::Channel(100)).is_none());
    Ok(())
}

#[test]
fn refusals_are_explained_and_never_recorded() -> Test {
    let long = "字".repeat(PERSONA_MAX_CHARS + 1);
    let limit = format!("最多 {PERSONA_MAX_CHARS} 字");
    for (first, expected) in [
        (json!([{"type":"persona","to":1}]), PERSONA_NO_TEXT),
        (change(1, &long), limit.as_str()),
        (change(1, NEW), PERSONA_UNCHANGED),
        (
            json!([{"type":"persona","to":1,"undo":true}]),
            PERSONA_NO_HISTORY,
        ),
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.settings.set(Scope::Guild(1), "persona", &json!(NEW))?;
        let (text, marks) = turn(&mut e, T, msg(501, OWNER, "改一下人设"), first)?;
        assert!(text.contains(expected), "{expected}");
        assert!(marks.is_empty() && f.history()?.is_empty());
        assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    }
    // 和默认一样就不单独存。
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.settings.set(Scope::Guild(1), "persona", &json!(NEW))?;
    let back = change(1, DEFAULT_PERSONA);
    let (text, _) = turn(&mut e, T, msg(501, OWNER, "用回默认人设"), back)?;
    assert!(text.contains("恢复了默认人设（全服务器）"));
    assert!(persona(&e, Scope::Guild(1)).is_none());
    Ok(())
}

#[test]
fn undo_steps_back_one_change_at_a_time() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    let undo = |to: i32| json!([{"type":"persona","to":to,"undo":true}]);
    let steps = [
        (change(1, "甲"), Some("甲"), "改好了"),
        (change(3, "乙"), Some("乙"), "改好了"),
        (undo(5), Some("甲"), "改回上一次修改之前的样子（全服务器）"),
        (undo(7), None, "改回上一次修改之前的样子（全服务器）"),
        (undo(9), None, PERSONA_NO_HISTORY),
    ];
    for (i, (first, want, note)) in steps.into_iter().enumerate() {
        let at = T + i as f64 * 30.;
        let ask = msg(501 + i as u64, OWNER, "下一步");
        // 第几句话就是第几号。
        let mut first = first;
        first[0]["to"] = json!(i + 1);
        let (text, _) = turn(&mut e, at, ask, first)?;
        assert!(text.contains(note), "{i}：{text}");
        assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), want, "{i}");
    }
    let rows = f.history()?;
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[2],
        (
            "undo".into(),
            Some("乙".into()),
            Some("甲".into()),
            "下一步".into()
        )
    );
    Ok(())
}

#[test]
fn a_card_on_screen_cannot_be_copied_into_the_persona() -> Test {
    let f = Fixture::new()?;
    let card =
        "小雨其实是退役的鲸鱼驯养员，左肩有一道海图形状的旧伤，只在满月的晚上唱歌，从不解释原因。";
    f.cards.put(1, 11, "小雨", card, "user", T)?;
    let mut e = f.engine()?;
    e.handle_message(msg(500, 11, "我来啦"), T)?;
    let copied = change(2, &format!("你也是这样的人：{card}"));
    let (text, marks) = turn(
        &mut e,
        T + 1.,
        msg(501, OWNER, "照着小雨改你的人设"),
        copied,
    )?;
    assert!(text.contains(card), "前提：这一轮看得到这张卡");
    assert!(text.contains(PERSONA_CARD));
    assert!(marks.is_empty() && persona(&e, Scope::Guild(1)).is_none());
    Ok(())
}

#[test]
fn a_change_already_made_is_not_repeated_after_a_stale_or_failed_answer() -> Test {
    for failed in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(501, OWNER, "毒舌一点"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let second = req(e.finish(r, Ok(done(change(1, NEW))), T + 1.)?);
        assert_eq!(e.take_marks().len(), 1);
        let result = if failed {
            Err(Failure::Rejected {
                status: Some(500),
                usage: None,
            })
        } else {
            e.settings
                .set(Scope::Guild(1), "web_search", &json!(false))?;
            Ok(done(say("好")))
        };
        let Step::Send(mut out) = e.finish(second, result, T + 2.)? else {
            panic!("办过了，不能从头再来，也不能不吭声")
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::React { message_id: 501, emoji }) if emoji == "⚠️"
        ));
        assert_eq!(f.history()?.len(), 1);
        assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    }
    Ok(())
}

struct Offline;
impl Http for Offline {
    async fn api(
        &self,
        _: &str,
        url: &str,
        _: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        panic!("不应联网：{url}")
    }
    async fn fetch(
        &self,
        url: &str,
        _: usize,
        _: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        panic!("不应联网：{url}")
    }
    async fn redirect_target(&self, url: &str) -> Result<Option<String>, FetchError> {
        panic!("不应联网：{url}")
    }
}

/// 看完角色卡再照着改：改完再问一次，回话才知道改没改成。
#[tokio::test(flavor = "current_thread")]
async fn after_reading_a_file_it_can_still_change_the_persona_once() -> Test {
    let f = Fixture::new()?;
    let limit = std::time::Duration::from_secs(30);
    let parser = Parser::new(env!("CARGO_BIN_EXE_dsbot"), "python", ".", limit);
    let svc = Services::new(&Offline, &f.cfg, &parser, "test", None);
    let mut e = f.engine()?.with_tools(&svc);
    let mut card = msg(500, 11, "");
    card.mentions_bot = false;
    card.files.push(FileAttachment {
        filename: "猫娘.txt".into(),
        size: 40,
        fetch: Some(Arc::new(|| {
            Box::pin(async { Ok("猫娘：说话结尾带喵，爱撒娇。".as_bytes().to_vec()) })
        })),
        ..Default::default()
    });
    e.handle_message(card, T)?;
    e.handle_message(
        msg(501, OWNER, "看看上面那张角色卡，照着改你的人设"),
        T + 300.,
    )?;
    let r = req(e.start(100, &info(), T + 300.)?);
    // 和看文件放在一起的“猜的人设”先不改，历史里也只记看文件。
    let both = json!([{"type":"read","to":1},{"type":"persona","to":2,"text":"猜的人设"}]);
    let Step::Tools(task) = e.finish(r, Ok(done(both)), T + 301.)? else {
        panic!("没有去读文件")
    };
    let ready = task.run(&svc, || T + 302.).await?;
    let second = req(e.finish_tools(ready, T + 302.)?);
    let text = body(&second);
    assert!(text.contains("说话结尾带喵") && !text.contains("猜的人设"));
    assert!(persona(&e, Scope::Guild(1)).is_none());

    let late = json!([
        {"type":"persona","to":2,"text":NEW},
        {"type":"reply","messages":["照这个改好了"]}
    ]);
    let third = req(e.finish(second, Ok(done(late)), T + 303.)?);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    assert!(body(&third).contains("改好了（全服务器）"));
    // 第三步不能再改。
    let again = json!([
        {"type":"persona","to":2,"text":"又改一次"},
        {"type":"reply","messages":["下一轮生效"]}
    ]);
    let step = e.finish(third, Ok(done(again)), T + 304.)?;
    assert_eq!(sent(&mut e, step)?, ["下一轮生效"]);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    let turns = f.db.record_turns(100)?;
    assert_eq!(turns.len(), 6);
    assert!(
        !turns
            .iter()
            .any(|t| t.content.to_string().contains("又改一次"))
    );
    Ok(())
}

/// 功能关着、办不了：照实告诉它，叫它的人照样有回话。
#[tokio::test(flavor = "current_thread")]
async fn unavailable_tools_are_explained_instead_of_silence() -> Test {
    for (action, keys, expected) in [
        (
            json!({"type":"search","query":"班次"}),
            &["web_search"][..],
            "想搜「班次」，但这里不能上网搜",
        ),
        (
            json!({"type":"image","query":"橘猫"}),
            &["images"][..],
            "想找「橘猫」的图，但这里不能上网找图",
        ),
        (
            json!({"type":"read","to":1}),
            &["files", "links"][..],
            "读文件的功能被关掉了",
        ),
        (
            json!({"type":"read","to":7}),
            &[][..],
            "#7 里没有能读的文件",
        ),
        (
            json!({"type":"music","op":"play","query":"稻香"}),
            &[][..],
            "这里不能点歌",
        ),
    ] {
        let (f, parser) = (Fixture::new()?, Parser::default());
        let svc = Services::new(&Offline, &f.cfg, &parser, "test", None);
        let mut e = f.engine()?.with_tools(&svc);
        for key in keys {
            e.settings.set(Scope::Guild(1), key, &json!(false))?;
        }
        let mut ask = msg(501, 11, "帮个忙");
        ask.files.push(FileAttachment {
            filename: "表格.zip".into(),
            size: 40,
            ..Default::default()
        });
        e.handle_message(ask, T)?;
        let step = e.start(100, &info(), T)?;
        let r = match step {
            Step::Tools(task) => {
                let ready = task.run(&svc, || T).await?;
                req(e.finish_tools(ready, T)?)
            }
            step => req(step),
        };
        let Step::Tools(task) = e.finish(r, Ok(done(json!([action]))), T + 1.)? else {
            panic!("{expected}：没有再问它")
        };
        let ready = task.run(&svc, || T + 2.).await?;
        let second = req(e.finish_tools(ready, T + 2.)?);
        assert!(body(&second).contains(expected), "{}", body(&second));
        let step = e.finish(second, Ok(done(say("办不了"))), T + 3.)?;
        assert_eq!(sent(&mut e, step)?, ["办不了"]);
    }
    Ok(())
}

#[test]
fn audit_edit_owner_request_before_persona_change() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "以后说话毒舌一点"), T)?;
    let r = req(e.start(100, &info(), T)?);
    e.handle_edit(msg(501, OWNER, "不用改了，取消"), true, T + 1.)?;
    let _ = e.finish(r, Ok(done(change(1, NEW))), T + 2.)?;
    assert!(
        f.history()?.is_empty(),
        "编辑后仍按旧指令修改了人设: {:?}",
        f.history()?
    );
    assert!(e.take_marks().is_empty());
    assert!(persona(&e, Scope::Guild(1)).is_none());
    Ok(())
}

#[test]
fn audit_delete_owner_request_in_shared_round() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "以后说话毒舌一点"), T)?;
    e.handle_message(msg(502, 11, "几号了"), T)?;
    let r = req(e.start(100, &info(), T)?);
    e.handle_delete(100, &[501])?;
    let _ = e.finish(r, Ok(done(change(1, NEW))), T + 2.)?;
    assert!(
        f.history()?.is_empty(),
        "撤回后仍修改了人设: {:?}",
        f.history()?
    );
    Ok(())
}

#[test]
fn editing_an_undo_request_keeps_the_change_available_to_undo_later() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    turn(&mut e, T, msg(501, OWNER, "换个人设"), change(1, NEW))?;
    let undo = json!([{"type":"persona","undo":true}]);
    e.handle_message(msg(502, OWNER, "撤销上次修改"), T + 30.)?;
    let r = req(e.start(100, &info(), T + 30.)?);
    e.handle_edit(msg(502, OWNER, "先别撤销"), true, T + 31.)?;
    let step = e.finish(r, Ok(done(undo.clone())), T + 32.)?;
    assert!(matches!(step, Step::Idle));
    // 照改过的话重新问，不是只告诉它没办成。
    let second = req(e.start(100, &info(), T + 32.)?);
    assert!(body(&second).contains("先别撤销") && !body(&second).contains("撤销上次修改"));
    assert!(e.take_marks().is_empty());
    assert_eq!(f.history()?.len(), 1);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    let step = e.finish(second, Ok(done(say("好"))), T + 33.)?;
    sent(&mut e, step)?;

    let (_, marks) = turn(&mut e, T + 90., msg(503, OWNER, "现在撤销"), undo)?;
    assert_eq!(marks, [503]);
    assert!(persona(&e, Scope::Guild(1)).is_none());
    Ok(())
}

/// 主人改了个错字：重新问一次就按改过的办好，不用他再说一遍。
#[test]
fn fixing_a_typo_in_a_persona_request_still_changes_it() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "以后说话毒蛇一点"), T)?;
    let r = req(e.start(100, &info(), T)?);
    e.handle_edit(msg(501, OWNER, "以后说话毒舌一点"), true, T + 1.)?;
    let step = e.finish(r, Ok(done(change(1, "变成一条毒蛇"))), T + 2.)?;
    assert!(matches!(step, Step::Idle));
    assert!(f.history()?.is_empty());
    let r = req(e.start(100, &info(), T + 2.)?);
    let second = req(e.finish(r, Ok(done(change(1, NEW))), T + 3.)?);
    let step = e.finish(second, Ok(done(say("改好了"))), T + 4.)?;
    assert_eq!(sent(&mut e, step)?, ["改好了"]);
    assert_eq!(e.take_marks(), [(100, 501, "📝")]);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    Ok(())
}

#[test]
fn editing_a_different_call_does_not_revoke_the_owner_request() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "换个人设"), T)?;
    e.handle_message(msg(502, 11, "几号了"), T)?;
    let r = req(e.start(100, &info(), T)?);
    e.handle_edit(msg(502, 11, "几点了"), true, T + 1.)?;
    let _ = e.finish(r, Ok(done(change(1, NEW))), T + 2.)?;
    assert_eq!(e.take_marks(), [(100, 501, "📝")]);
    assert_eq!(persona(&e, Scope::Guild(1)).as_deref(), Some(NEW));
    Ok(())
}

#[test]
fn audit_truncated_scope() -> Test {
    let change = r#"{"type":"persona","to":1,"text":"新设定","scope":"channel"}"#;
    for raw in [
        r#"{"actions":[{"type":"persona","to":1,"text":"新设定","scope":"chan"#.into(),
        format!("[{change}"),
        format!("```json\n{change}"),
    ] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(501, OWNER, "只改本频道人设"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let cut = || Completion {
            content: raw.clone(),
            finish_reason: Some("length".into()),
            ..Default::default()
        };
        let again = req(e.finish(r, Ok(cut()), T + 1.)?);
        let _ = e.finish(again, Ok(cut()), T + 2.)?;
        assert!(persona(&e, Scope::Guild(1)).is_none());
        assert!(persona(&e, Scope::Channel(100)).is_none());
        // 两次都没写完：没改成，也不能一声不吭。
        assert!(f.history()?.is_empty(), "{raw}");
        assert_eq!(e.take_marks(), [(100, 501, "⚠️")], "{raw}");
    }
    Ok(())
}

/// 主人在私信里说“这里换个人设”，改的就是这段私信。改完要真的用上，别处不受影响。
#[test]
fn a_persona_for_this_private_chat_is_really_used_there() -> Test {
    let f = Fixture::new()?;
    f.db.switch_dm(900, OWNER as i64, 1)?;
    let mut e = f.engine()?;
    let private = |mid, text: &str| IncomingMessage {
        channel_id: 900,
        private: true,
        ..msg(mid, OWNER, text)
    };
    let here = ChannelInfo {
        dm_user: Some(OWNER),
        dm_with: Some("阿凯".into()),
        ..info()
    };
    e.handle_message(private(501, "这里换个人设"), T)?;
    let r = req(e.start(900, &here, T + 9.)?);
    let wanted = json!([{"type":"persona","to":1,"text":NEW,"scope":"channel"}]);
    let again = req(e.finish(r, Ok(done(wanted)), T + 10.)?);
    let step = e.finish(again, Ok(done(say("换好了"))), T + 11.)?;
    assert_eq!(sent(&mut e, step)?, ["换好了"]);
    assert_eq!(persona(&e, Scope::Channel(900)).as_deref(), Some(NEW));
    // 改人设的那一步也留在记录里，所以只看开头的人设。
    let system = |r: &Request<'_>| json!(r.payload())["messages"][0]["content"].to_string();
    e.handle_message(private(502, "说句话"), T + 60.)?;
    let r = req(e.start(900, &here, T + 69.)?);
    assert!(system(&r).contains(NEW));
    e.handle_message(msg(503, 11, "说句话"), T + 80.)?;
    let r = req(e.start(100, &info(), T + 80.)?);
    assert!(!system(&r).contains(NEW));
    Ok(())
}

/// 人设已经改了，正要回话时清空了记忆：照旧记录写的回话不要，也不再改一次，加个 ⚠️。
#[test]
fn clearing_memory_after_a_change_does_not_bring_the_old_record_back() -> Test {
    let f = Fixture::new()?;
    let mut e = f.engine()?;
    e.handle_message(msg(501, OWNER, "换个人设"), T)?;
    let r = req(e.start(100, &info(), T)?);
    let again = req(e.finish(r, Ok(done(change(1, NEW))), T + 1.)?);
    e.reset_linked(100)?;
    let Step::Send(mut out) = e.finish(again, Ok(done(say("换好了"))), T + 2.)? else {
        panic!("没有下文")
    };
    let Some(Outgoing::React { message_id, emoji }) = e.next_send(&mut out)? else {
        panic!("旧的回话还是发了")
    };
    assert_eq!((message_id, emoji.as_str()), (501, "⚠️"));
    e.acknowledge(&mut out, true)?;
    assert!(e.next_send(&mut out)?.is_none());
    drop(out);
    assert!(f.db.record_turns(100)?.is_empty());
    assert_eq!(f.history()?.len(), 1);
    assert!(matches!(e.start(100, &info(), T + 3.)?, Step::Idle));
    Ok(())
}

/// 事办了、话没说成：这几条不留在队列里，免得下一轮看成还没办，又办一次。
#[test]
fn a_change_already_made_is_not_offered_again_when_the_round_is_dropped() -> Test {
    for edited in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        e.handle_message(msg(501, OWNER, "换个人设"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let again = req(e.finish(r, Ok(done(change(1, NEW))), T + 1.)?);
        let answer = if edited {
            e.handle_edit(msg(501, OWNER, "换个人设，再提醒我吃药"), true, T + 2.)?;
            json!([{"type":"remind","to":1,"minutes":30,"text":"吃药"}])
        } else {
            e.settings
                .set(Scope::Channel(100), "vision", &json!(false))?;
            say("换好了")
        };
        let Step::Send(mut out) = e.finish(again, Ok(done(answer)), T + 3.)? else {
            panic!("没有下文")
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::React {
                message_id: 501,
                ..
            })
        ));
        e.acknowledge(&mut out, true)?;
        drop(out);
        e.handle_message(msg(502, 11, "在吗"), T + 60.)?;
        let r = req(e.start(100, &info(), T + 60.)?);
        // 原话改过的，办过什么写在记录里。设置变了的，这一段不再提。
        assert_eq!(body(&r).contains("换个人设"), edited);
        assert_eq!(body(&r).contains("下面的事已经办了"), edited);
        assert_eq!(f.history()?.len(), 1);
    }
    Ok(())
}

/// 办过的只是其中一条。同一轮里别人说的话还没记下来，不能跟着一起丢掉。
#[test]
fn chatter_next_to_a_finished_order_is_kept() -> Test {
    for deleted in [false, true] {
        let f = Fixture::new()?;
        let mut e = f.engine()?;
        let chat = IncomingMessage {
            mentions_bot: false,
            ..msg(500, 11, "今晚八点开会")
        };
        e.handle_message(chat, T - 1.)?;
        e.handle_message(msg(501, OWNER, "换个人设"), T)?;
        let r = req(e.start(100, &info(), T)?);
        let again = req(e.finish(r, Ok(done(change(2, NEW))), T + 1.)?);
        if deleted {
            e.handle_delete(100, &[501])?;
        } else {
            e.settings
                .set(Scope::Channel(100), "vision", &json!(false))?;
        }
        drop(e.finish(again, Ok(done(say("换好了"))), T + 2.)?);
        e.handle_message(msg(502, 11, "刚才说几点"), T + 60.)?;
        let r = req(e.start(100, &info(), T + 60.)?);
        assert!(body(&r).contains("今晚八点开会"), "{deleted}");
        assert!(!body(&r).contains("换个人设"), "{deleted}");
        assert_eq!(f.history()?.len(), 1);
    }
    Ok(())
}
