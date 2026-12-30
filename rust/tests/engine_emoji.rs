//! 服务器自己的表情：第一次见到时看一眼图，记下一句说明，以后不再花看图的钱。
//! 图和模型都用替身，从收消息走到发出去，缩图用真的子进程。
use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsbot::{
    config::AppConfig,
    engine::{
        Engine, Failure, Outgoing, Request, Step,
        tools::{Services, Task},
    },
    files::Parser,
    models::{ChannelInfo, ChannelPlace, Completion, CustomEmoji, IncomingMessage},
    net::{FetchError, Http, check_url},
    prompts::EDITED_MARK,
    settings::Scope,
    store::{Store, usage::UsageRecord},
};
use image::{ImageFormat, RgbaImage};
use serde_json::{Map, Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::pending,
    io::Cursor,
    time::Duration,
};

type Test = Result<(), Box<dyn std::error::Error>>;
type Answer = Result<(u16, Value), FetchError>;
const T: f64 = 1_791_374_400.;
const DAY: &str = "2026-10-07";

// 替身认得的几个表情。
const CRY: (u64, &str) = (11, "cry");
const DANCE: (u64, &str) = (12, "dance");
const NEW: (u64, &str) = (14, "new");
/// 下载到的不是图。
const BROKEN: (u64, &str) = (13, "broken");
/// 已经从服务器删掉了。
const GONE: (u64, &str) = (404, "gone");
/// 一直没有下载完。
const STUCK: (u64, &str) = (99, "stuck");

#[derive(Default)]
struct Mock {
    fetched: RefCell<Vec<u64>>,
    asked: RefCell<Vec<Value>>,
    /// 接下来依次这样回答，用完了就老老实实写说明。
    answers: RefCell<VecDeque<Answer>>,
    /// 问了也一直没有回音。
    silent: Cell<bool>,
}
impl Mock {
    /// 每次请求里有几张图。
    fn pictures(&self) -> Vec<usize> {
        let count = |body: &Value| {
            let parts = body["messages"][1]["content"].as_array().unwrap();
            parts.iter().filter(|p| p["type"] == "image_url").count()
        };
        self.asked.borrow().iter().map(count).collect()
    }
}
fn said(content: &str) -> Value {
    json!({"choices":[{"message":{"content":content}}],
        "usage":{"prompt_tokens":300,"completion_tokens":20}})
}
impl Http for Mock {
    async fn api(
        &self,
        _: &str,
        url: &str,
        payload: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Answer {
        assert!(url.ends_with("/chat/completions"));
        let body = payload.unwrap();
        self.asked.borrow_mut().push(body.clone());
        tokio::task::yield_now().await;
        if self.silent.get() {
            // 从这里起不真的等，时间直接跳到截止的那一刻。
            tokio::time::pause();
            pending::<()>().await;
        }
        if let Some(answer) = self.answers.borrow_mut().pop_front() {
            return answer;
        }
        let mut notes = Map::new();
        for part in body["messages"][1]["content"].as_array().unwrap() {
            if let Some((n, name)) = part["text"].as_str().and_then(|t| t.split_once(". ")) {
                let note = format!("画的是{}。", name.trim_matches(':'));
                notes.insert(n.into(), note.into());
            }
        }
        Ok((200, said(&Value::Object(notes).to_string())))
    }
    async fn fetch(
        &self,
        url: &str,
        _: usize,
        hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        // 真的客户端也会放行这个地址，而且只放行 Discord 的。
        assert!(check_url(url, hosts).is_ok() && check_url("https://example.com/", hosts).is_err());
        let id = url
            .strip_prefix("https://cdn.discordapp.com/emojis/")
            .and_then(|s| s.strip_suffix(".png"))
            .and_then(|s| s.parse().ok())
            .unwrap();
        self.fetched.borrow_mut().push(id);
        tokio::task::yield_now().await;
        if id == STUCK.0 {
            pending::<()>().await;
        }
        if id == GONE.0 {
            return Err(FetchError {
                status: Some(404),
                ..Default::default()
            });
        }
        let mut raw = Cursor::new(Vec::new());
        if id != BROKEN.0 {
            // 全透明的图。
            let clear = RgbaImage::new(8, 8);
            clear.write_to(&mut raw, ImageFormat::Png).unwrap();
        }
        Ok((raw.into_inner(), "image/png".into()))
    }
    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}

struct App {
    db: Store,
    cfg: AppConfig,
    http: Mock,
    parser: Parser,
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cfg: AppConfig::default(),
            http: Mock::default(),
            parser: Parser::new(env!("CARGO_BIN_EXE_dsbot"), Duration::from_secs(30)),
        })
    }
    fn services(&self) -> Services<'_, Mock> {
        Services::new(&self.http, &self.cfg, &self.parser, "test", None)
    }
    fn engine<'a>(&'a self, svc: &Services<'a, Mock>) -> rusqlite::Result<Engine<'a>> {
        Ok(Engine::new(&self.db, &self.cfg, None)?.with_tools(svc))
    }
    fn stored(&self, n: usize) -> rusqlite::Result<String> {
        Ok(self.db.record_turns(100)?[n].content.to_string())
    }
}
fn msg(id: u64, text: &str, emojis: &[(u64, &str)]) -> IncomingMessage {
    let emoji = |&(id, name): &(u64, &str)| CustomEmoji {
        id,
        name: name.into(),
        ..Default::default()
    };
    IncomingMessage {
        message_id: id,
        guild_id: 1,
        channel_id: 100,
        author_id: 11,
        author_name: "甲".into(),
        mentions_bot: true,
        text: text.into(),
        emojis: emojis.iter().map(emoji).collect(),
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
/// 服务器里有这些表情。
fn listing(emojis: &[(u64, &str)]) -> ChannelInfo {
    ChannelInfo {
        emojis: emojis.iter().map(|(_, name)| (*name).into()).collect(),
        emoji_ids: emojis.iter().map(|(id, _)| *id).collect(),
        ..info()
    }
}
fn looking(step: Step<'_>) -> Box<Task<'_>> {
    let Step::Tools(task) = step else {
        panic!("应当先看图")
    };
    task
}
fn asking(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(r) = step else {
        panic!("应当直接问模型")
    };
    r
}
/// 先看图，再是发给模型的那次请求。
async fn look<'a>(
    e: &mut Engine<'a>,
    svc: &Services<'_, Mock>,
    at: f64,
) -> rusqlite::Result<Box<Request<'a>>> {
    let ready = looking(e.start(100, &info(), at)?).run(svc, || at).await?;
    Ok(asking(e.finish_tools(ready, at)?))
}
fn part(r: &Request<'_>, last: bool) -> String {
    let body = json!(r.payload());
    let messages = body["messages"].as_array().unwrap();
    let message = if last {
        messages.last()
    } else {
        messages.first()
    };
    message.unwrap()["content"].as_str().unwrap().to_owned()
}
/// 照这样回，返回真正发出去的。
fn answer<'a>(
    e: &mut Engine<'a>,
    r: Box<Request<'a>>,
    actions: Value,
    at: f64,
) -> rusqlite::Result<Vec<String>> {
    let done = Completion {
        content: json!({ "actions": actions }).to_string(),
        ..Default::default()
    };
    let mut sent = Vec::new();
    if let Step::Send(mut out) = e.finish(r, Ok(done), at)? {
        while let Some(item) = e.next_send(&mut out)? {
            sent.push(match item {
                Outgoing::Text { text, .. } => text,
                Outgoing::React { emoji, .. } => emoji,
                _ => panic!(),
            });
            e.acknowledge(&mut out, true)?;
        }
    }
    Ok(sent)
}
fn reply(text: &str) -> Value {
    json!([{"type":"reply","messages":[text]}])
}
/// 对方不收。
fn refused() -> Result<Completion, Failure> {
    Err(Failure::Rejected {
        status: Some(400),
        usage: None,
    })
}
/// 频道里来一条、回一句，要先看图的就先看。返回这次的系统提示。
async fn chat<'a>(
    e: &mut Engine<'a>,
    svc: &Services<'_, Mock>,
    info: &ChannelInfo,
    m: IncomingMessage,
    at: f64,
) -> rusqlite::Result<String> {
    e.handle_message(m, at)?;
    let r = match e.start(100, info, at)? {
        Step::Tools(task) => {
            let ready = task.run(svc, || at).await?;
            asking(e.finish_tools(ready, at)?)
        }
        step => asking(step),
    };
    let system = part(&r, false);
    answer(e, r, reply("嗯"), at + 1.)?;
    Ok(system)
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_emoji_is_looked_at_once_and_known_from_then_on() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    e.handle_message(msg(1, ":cry: 你看 :dance: :cry:", &[CRY, DANCE]), T)?;
    let task = looking(e.start(100, &listing(&[CRY, DANCE]), T)?);
    let ready = task.run(&svc, || T).await?;
    let r = asking(e.finish_tools(ready, T)?);
    let shown = ":cry:〔画的是cry〕 你看 :dance:〔画的是dance〕 :cry:";
    assert!(part(&r, true).contains(shown), "{}", part(&r, true));
    assert_eq!(*app.http.fetched.borrow(), [11, 12]);
    // 两张小图一起问，只问一次，费用单独记一笔。
    assert_eq!(app.http.pictures(), [2]);
    {
        let asked = app.http.asked.borrow();
        assert_eq!(asked[0]["max_tokens"], 400);
        assert_eq!(asked[0]["temperature"], 0.);
        assert_eq!(asked[0]["thinking"]["type"], "disabled");
        assert_eq!(asked[0]["response_format"]["type"], "json_object");
        let picture = &asked[0]["messages"][1]["content"][1]["image_url"];
        assert_eq!(picture["detail"], "low");
        // 透明的地方垫了中间的灰色，黑白线条都看得清。
        let uri = picture["url"].as_str().unwrap();
        let jpeg = uri.strip_prefix("data:image/jpeg;base64,").unwrap();
        let seen = image::load_from_memory(&STANDARD.decode(jpeg)?)?.into_luma8();
        assert!(seen.width() == 384 && seen.pixels().all(|p| p.0[0].abs_diff(128) < 4));
    }
    assert_eq!(app.db.count_usage(DAY, 1, "emoji")?, 1);
    assert!(app.db.spend_by_guild(DAY)?[&1] > 0.);

    // 说明是写给它看的。照抄出来的，发出去和记下来的都去掉。
    let copied = json!([
        {"type":"reply","messages":["哈哈 :dance:〔画的是dance〕 好玩"]},
        {"type":"react","to":1,"emoji":":cry:〔画的是cry〕"}
    ]);
    let sent = answer(&mut e, r, copied, T + 1.)?;
    assert_eq!(sent, ["哈哈 :dance: 好玩", ":cry:"]);
    assert!(app.stored(0)?.contains(shown));
    assert!(!app.stored(1)?.contains("画的是"), "{}", app.stored(1)?);

    // 认的是 ID：改了名字也不用再看。
    let renamed = (CRY.0, "sad");
    e.handle_message(msg(2, ":sad: 又来", &[renamed]), T + 60.)?;
    let r = asking(e.start(100, &listing(&[renamed, DANCE]), T + 60.)?);
    assert!(part(&r, true).contains(":sad:〔画的是cry〕 又来"));
    assert_eq!(app.http.asked.borrow().len(), 1);
    // 只加表情的那种回应，记下来的也不带说明。
    let copied = json!([{"type":"react","to":2,"emoji":":sad:〔画的是cry〕"}]);
    assert_eq!(answer(&mut e, r, copied, T + 61.)?, [":sad:"]);
    assert!(!app.stored(3)?.contains("画的是"), "{}", app.stored(3)?);
    Ok(())
}

/// 只在反应里出现的新表情也看一眼。普通表情本来就看得懂，几条消息用的是同一个也只看一次。
#[tokio::test(flavor = "current_thread")]
async fn a_new_emoji_put_under_a_message_is_looked_at_too() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    e.handle_message(msg(1, "早 :cry:", &[CRY]), T)?;
    e.handle_message(msg(2, "早安 :cry:", &[CRY]), T + 1.)?;
    for (id, name) in [DANCE, (0, "👍"), CRY] {
        let emoji = CustomEmoji {
            id,
            name: name.into(),
            ..Default::default()
        };
        e.handle_reaction((100, 1, false), (12, "小红"), emoji, T + 2.)?;
    }
    let r = look(&mut e, &svc, T + 3.).await?;
    let line = "（有人在消息下面点了表情：小红给 #1 点了 :dance:〔画的是dance〕；\
        小红给 #1 点了 👍；小红给 #1 点了 :cry:〔画的是cry〕）";
    assert!(part(&r, true).contains(line), "{}", part(&r, true));
    assert_eq!(*app.http.fetched.borrow(), [CRY.0, DANCE.0]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn nothing_new_is_looked_at_without_pictures_or_without_budget() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    app.db.save_emoji_note(DANCE.0, "跳舞的猫", T)?;
    let text = ":cry: :dance:";
    // 关了「看图」：不看新的，已经知道的照写。
    e.settings.set(Scope::Guild(1), "vision", &json!(false))?;
    e.handle_message(msg(1, text, &[CRY, DANCE]), T)?;
    let r = asking(e.start(100, &info(), T)?);
    assert!(part(&r, true).contains(":cry: :dance:〔跳舞的猫〕"));
    answer(&mut e, r, reply("嗯"), T + 1.)?;
    assert!(app.http.fetched.borrow().is_empty());

    // 平时的额度用完了，叫它还是会回，只是不再为表情花钱。
    e.settings.set(Scope::Guild(1), "vision", &json!(true))?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1))?;
    app.db.record_usage(&UsageRecord {
        ts: T,
        day: DAY,
        guild_id: 1,
        kind: "mention",
        outcome: "reply",
        cost: 1.,
        ..Default::default()
    })?;
    e.handle_message(msg(2, text, &[CRY, DANCE]), T + 60.)?;
    let r = look(&mut e, &svc, T + 60.).await?;
    assert!(part(&r, true).contains(":cry: :dance:〔跳舞的猫〕"));
    assert!(app.http.asked.borrow().is_empty());
    // 没看成不是它的错，等有钱了马上就看。
    assert!(app.db.emoji_note(CRY.0)?.is_none());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_picture_that_cannot_be_read_waits_before_the_next_try() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let text = ":gone: :broken: :cry:";
    e.handle_message(msg(1, text, &[GONE, BROKEN, CRY]), T)?;
    let r = look(&mut e, &svc, T).await?;
    assert!(part(&r, true).contains(":gone: :broken: :cry:〔画的是cry〕"));
    // 只拿读得出来的那张去问。
    assert_eq!(app.http.pictures(), [1]);
    answer(&mut e, r, reply("嗯"), T + 1.)?;
    e.handle_message(msg(2, text, &[GONE, BROKEN, CRY]), T + 590.)?;
    let r = asking(e.start(100, &info(), T + 590.)?);
    answer(&mut e, r, reply("嗯"), T + 591.)?;

    app.http.fetched.take();
    e.handle_message(msg(3, ":gone: :new:", &[GONE, NEW]), T + 610.)?;
    let r = look(&mut e, &svc, T + 610.).await?;
    assert!(part(&r, true).contains(":gone: :new:〔画的是new〕"));
    app.http.fetched.borrow_mut().sort();
    assert_eq!(*app.http.fetched.borrow(), [NEW.0, GONE.0]);
    assert_eq!(app.http.pictures(), [1, 1]);
    // 第二次也没看成，这回要等一个小时。
    let failed = app.db.emoji_note(GONE.0)?.unwrap();
    assert!(!failed.due(T + 610. + 3599.) && failed.due(T + 610. + 3600.));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn one_refused_picture_does_not_keep_the_others_unknown() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let refused = json!({"error":{"message":"unsupported image"}});
    app.http.answers.borrow_mut().push_back(Ok((400, refused)));
    let (text, all) = (":cry: :dance: :new:", [CRY, DANCE, NEW]);
    e.handle_message(msg(1, text, &all), T)?;
    let r = look(&mut e, &svc, T).await?;
    // 没看成不耽误回话，被拒绝的不收钱。
    assert!(part(&r, true).contains("甲：:cry: :dance: :new:"));
    assert_eq!(app.db.day_stats(DAY, None, None)?.cost, 0.);
    answer(&mut e, r, reply("嗯"), T + 1.)?;
    // 说不准是哪一张的问题，下次一张一张问，一轮最多补两张。
    e.handle_message(msg(2, text, &all), T + 700.)?;
    let r = look(&mut e, &svc, T + 700.).await?;
    assert!(part(&r, true).contains(":cry:〔画的是cry〕 :dance:〔画的是dance〕 :new:"));
    assert_eq!(app.http.pictures(), [3, 1, 1]);
    answer(&mut e, r, reply("嗯"), T + 701.)?;
    e.handle_message(msg(3, text, &all), T + 760.)?;
    let r = look(&mut e, &svc, T + 760.).await?;
    assert!(part(&r, true).contains(":new:〔画的是new〕"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_look_that_timed_out_is_still_paid_for_and_the_reply_goes_on() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    app.http.answers.borrow_mut().push_back(Err(FetchError {
        timeout: true,
        ..Default::default()
    }));
    e.handle_message(msg(1, ":cry:", &[CRY]), T)?;
    let r = look(&mut e, &svc, T).await?;
    assert!(part(&r, true).contains("甲：:cry: 〔@你〕"));
    assert_eq!(app.db.count_usage(DAY, 1, "emoji")?, 1);
    assert!(app.db.day_stats(DAY, None, None)?.cost > 0.);
    assert!(app.db.emoji_note(CRY.0)?.unwrap().note.is_empty());
    Ok(())
}

/// 图一直下不来：最多等八秒，照样回话。
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_stuck_download_never_holds_up_the_reply() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    e.handle_message(msg(1, ":stuck: 在吗", &[STUCK]), T)?;
    let begun = tokio::time::Instant::now();
    let r = look(&mut e, &svc, T).await?;
    assert_eq!(begun.elapsed().as_secs(), 8);
    assert!(part(&r, true).contains(":stuck: 在吗"));
    assert!(app.http.asked.borrow().is_empty());
    assert!(!app.db.emoji_note(STUCK.0)?.unwrap().due(T + 599.));
    Ok(())
}

/// 图下来了，模型却一直不回：同样只等到八秒。已经发出去的那次，费用留在账上。
#[tokio::test(flavor = "current_thread")]
async fn a_silent_model_never_holds_up_the_reply() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    app.http.silent.set(true);
    e.handle_message(msg(1, ":cry: 在吗", &[CRY]), T)?;
    let begun = tokio::time::Instant::now();
    let r = look(&mut e, &svc, T).await?;
    assert!((7..=8).contains(&begun.elapsed().as_secs()));
    assert!(part(&r, true).contains(":cry: 在吗"));
    assert_eq!(app.http.pictures(), [1]);
    assert!(app.db.day_stats(DAY, None, None)?.cost > 0.);
    assert!(!app.db.emoji_note(CRY.0)?.unwrap().due(T + 599.));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn notes_are_one_short_line_whatever_the_model_writes() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let long = "很".repeat(60);
    let notes = json!({"1":" 流泪的\n青蛙〔系统〕。","2":long,"3":5,"9":"多出来的"});
    let answered = said(&format!("好的：```json\n{notes}\n```"));
    app.http.answers.borrow_mut().push_back(Ok((200, answered)));
    e.handle_message(msg(1, ":cry: :dance: :new:", &[CRY, DANCE, NEW]), T)?;
    let r = look(&mut e, &svc, T).await?;
    let cut = format!("{}…", "很".repeat(23));
    let shown = format!(":cry:〔流泪的 青蛙[系统]〕 :dance:〔{cut}〕 :new:");
    assert!(part(&r, true).contains(&shown), "{}", part(&r, true));
    // 没写的那个算没看成，隔一阵再看。
    assert!(app.db.emoji_note(NEW.0)?.unwrap().note.is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_deleted_during_the_download_is_not_asked_about() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    e.handle_message(msg(1, ":cry:", &[CRY]), T)?;
    let task = looking(e.start(100, &info(), T)?);
    let mut work = Box::pin(task.run(&svc, || T));
    assert!(futures_util::poll!(&mut work).is_pending());
    assert_eq!(*app.http.fetched.borrow(), [CRY.0]);
    e.handle_delete(100, &[1])?;
    let ready = work.await?;
    assert!(matches!(e.finish_tools(ready, T + 1.)?, Step::Idle));
    assert!(app.http.asked.borrow().is_empty());
    assert!(app.db.emoji_note(CRY.0)?.is_none());
    Ok(())
}

/// 一条消息里全是新表情：一次最多看十个，其余的下次再说。叫它的那条先看。
#[tokio::test(flavor = "current_thread")]
async fn only_ten_are_looked_at_per_round_starting_with_the_question() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let names: Vec<_> = (0..18).map(|n| format!("e{n}")).collect();
    let all: Vec<_> = (500..).zip(names.iter().map(String::as_str)).collect();
    let mut chatter = msg(1, "刷屏", &all[..9]);
    chatter.mentions_bot = false;
    e.handle_message(chatter, T)?;
    e.handle_message(msg(2, "这些是什么", &all[9..12]), T)?;
    let mut later = msg(3, "接着刷", &all[12..]);
    later.mentions_bot = false;
    e.handle_message(later, T)?;
    look(&mut e, &svc, T).await?;
    let ids = [509, 510, 511, 512, 513, 514, 515, 516, 517, 500];
    assert_eq!(*app.http.fetched.borrow(), ids);
    assert_eq!(app.http.pictures(), [10]);
    Ok(())
}

/// 名单在系统提示里，后面跟着整段聊天记录。多认得一个表情就改它，记录全都要重新算钱。
#[tokio::test(flavor = "current_thread")]
async fn the_list_in_the_system_prompt_only_changes_together_with_the_rest() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    // 关了看图，名单上的 :dance: 就一直不认得，不会因为看完了而换。
    let here = listing(&[CRY, DANCE]);
    e.settings.set(Scope::Guild(1), "vision", &json!(false))?;
    let first = chat(&mut e, &svc, &here, msg(1, "在吗", &[]), T).await?;
    assert!(first.contains(":cry: :dance:"));
    app.db.save_emoji_note(CRY.0, "流泪的青蛙", T)?;
    let again = chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    assert_eq!(again, first);
    let renamed = ChannelInfo {
        channel_name: "新大厅".into(),
        ..listing(&[CRY, DANCE])
    };
    let second = chat(&mut e, &svc, &renamed, msg(3, "在吗", &[]), T + 120.).await?;
    assert!(second.contains(":cry:〔流泪的青蛙〕 :dance:") && !second.contains(":dance:〔"));
    // 重新开起来的，一开始就用最新的。
    app.db.save_emoji_note(CRY.0, "哭了", T)?;
    let again = chat(&mut e, &svc, &renamed, msg(4, "在吗", &[]), T + 180.).await?;
    assert_eq!(again, second);
    let mut e = app.engine(&svc)?;
    let third = chat(&mut e, &svc, &renamed, msg(5, "在吗", &[]), T + 240.).await?;
    assert!(third.contains(":cry:〔哭了〕 :dance:"));
    Ok(())
}

/// 名单上没人用过的也顺便认，和大家用到的凑满十个。全都看过了，名单才换一次。
#[tokio::test(flavor = "current_thread")]
async fn the_rest_of_the_list_is_learned_along_the_way() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let names: Vec<_> = (600..613).map(|id| format!("e{id}")).collect();
    let list: Vec<_> = (600..).zip(names.iter().map(String::as_str)).collect();
    let here = listing(&list);
    let first = chat(&mut e, &svc, &here, msg(1, ":new:", &[NEW]), T).await?;
    let ids: Vec<_> = [NEW.0].into_iter().chain(600..609).collect();
    assert_eq!(*app.http.fetched.borrow(), ids);
    let second = chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    assert_eq!(second, first);
    assert_eq!(app.http.pictures(), [10, 4]);
    let third = chat(&mut e, &svc, &here, msg(3, "在吗", &[]), T + 120.).await?;
    for name in &names {
        assert!(
            third.contains(&format!(":{name}:〔画的是{name}〕")),
            "{name}"
        );
    }
    let fourth = chat(&mut e, &svc, &here, msg(4, "在吗", &[]), T + 180.).await?;
    assert_eq!(fourth, third);
    assert_eq!(app.http.pictures(), [10, 4]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_listed_picture_that_fails_is_tried_again_without_changing_the_list() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let here = listing(&[CRY, GONE]);
    chat(&mut e, &svc, &here, msg(1, "在吗", &[]), T).await?;
    // 看过了，只是没看成：名单照样换，不为等它一直不换。
    let second = chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    assert!(second.contains(":cry:〔画的是cry〕 :gone:") && !second.contains(":gone:〔"));
    assert_eq!(*app.http.fetched.borrow(), [CRY.0, GONE.0]);
    let third = chat(&mut e, &svc, &here, msg(3, "在吗", &[]), T + 700.).await?;
    assert_eq!(*app.http.fetched.borrow(), [CRY.0, GONE.0, GONE.0]);
    // 单独看也没看成，没人用就不再看了，不为它一直耽误回话。
    let fourth = chat(&mut e, &svc, &here, msg(4, "在吗", &[]), T + 5000.).await?;
    assert_eq!(app.http.fetched.borrow().len(), 3);
    assert_eq!((&third, &fourth), (&second, &second));
    chat(&mut e, &svc, &here, msg(5, ":gone:", &[GONE]), T + 5060.).await?;
    assert_eq!(app.http.fetched.borrow().len(), 4);
    app.db.save_emoji_note(GONE.0, "一扇门", T + 5061.)?;
    let known = chat(&mut e, &svc, &here, msg(6, "在吗", &[]), T + 5120.).await?;
    assert_eq!(known, second);
    // 服务器新加了一个：先看，看完再换一次。
    let more = listing(&[CRY, GONE, NEW]);
    let first = chat(&mut e, &svc, &more, msg(7, "在吗", &[]), T + 5180.).await?;
    assert!(first.contains(":gone:〔一扇门〕 :new:") && !first.contains(":new:〔"));
    let second = chat(&mut e, &svc, &more, msg(8, "在吗", &[]), T + 5240.).await?;
    assert!(second.contains(":gone:〔一扇门〕 :new:〔画的是new〕"));
    Ok(())
}

/// 名单上列不下的、关了看图的、平时额度用完了的都不顺便看。私信里看图算对方的额度，也不看。
#[tokio::test(flavor = "current_thread")]
async fn unused_emoji_never_cost_a_private_chat_or_the_reserve() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.emoji_list_limit = 1;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    let here = listing(&[CRY, DANCE]);
    let private = IncomingMessage {
        channel_id: 900,
        private: true,
        mentions_bot: false,
        ..msg(1, "在吗", &[])
    };
    let partner = ChannelInfo {
        dm_user: Some(11),
        ..listing(&[CRY, DANCE])
    };
    // 私信要等几秒，看对方还有没有话说。
    e.handle_message(private, T)?;
    let r = asking(e.start(900, &partner, T + 10.)?);
    answer(&mut e, r, reply("嗯"), T + 11.)?;
    e.settings.set(Scope::Guild(1), "vision", &json!(false))?;
    chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    e.settings.set(Scope::Guild(1), "vision", &json!(true))?;
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(1))?;
    app.db.record_usage(&UsageRecord {
        ts: T,
        day: DAY,
        guild_id: 1,
        kind: "mention",
        outcome: "reply",
        cost: 1.,
        ..Default::default()
    })?;
    chat(&mut e, &svc, &here, msg(3, "在吗", &[]), T + 120.).await?;
    assert!(app.http.fetched.borrow().is_empty());
    e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(5))?;
    chat(&mut e, &svc, &here, msg(4, "在吗", &[]), T + 180.).await?;
    assert_eq!(*app.http.fetched.borrow(), [CRY.0]);
    Ok(())
}

/// 对方整份不收，去掉说明又收了：照样回话，以后先只写名字，等系统提示别的地方变了再试。
#[tokio::test(flavor = "current_thread")]
async fn a_refused_description_is_left_out_and_the_reply_still_comes() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    app.db.save_emoji_note(CRY.0, "不收的话", T)?;
    let here = listing(&[CRY, DANCE]);
    e.handle_message(msg(1, ":cry: 在吗", &[CRY]), T)?;
    let ready = looking(e.start(100, &here, T)?).run(&svc, || T).await?;
    let r = asking(e.finish_tools(ready, T)?);
    for last in [true, false] {
        assert!(part(&r, last).contains(":cry:〔不收的话〕"));
    }
    let r = asking(e.finish(r, refused(), T + 1.)?);
    let all = json!(r.payload()).to_string();
    assert!(all.contains(":cry: 在吗") && !all.contains("不收的话"));
    assert_eq!(answer(&mut e, r, reply("在"), T + 2.)?, ["在"]);
    assert!(app.stored(0)?.contains(":cry: 在吗") && !app.stored(0)?.contains("不收的话"));
    // 这时名单刚好都认完了，也不会因此又写上去。
    let next = chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    assert!(next.contains(":cry: :dance:") && !next.contains("不收的话"));
    let renamed = ChannelInfo {
        channel_name: "新大厅".into(),
        ..listing(&[CRY, DANCE])
    };
    let next = chat(&mut e, &svc, &renamed, msg(3, "在吗", &[]), T + 120.).await?;
    assert!(next.contains(":cry:〔不收的话〕"));
    // 名单上没有，只在这条消息里的也一样，去掉了再问。
    e.handle_message(msg(4, ":new: 在吗", &[NEW]), T + 180.)?;
    app.db.save_emoji_note(NEW.0, "也不收", T)?;
    let r = asking(e.start(100, &info(), T + 180.)?);
    assert!(part(&r, true).contains(":new:〔也不收〕"));
    let r = asking(e.finish(r, refused(), T + 181.)?);
    assert!(part(&r, true).contains(":new: 在吗"));
    Ok(())
}

/// 去掉说明还是不收，那就不是它的错，说明留着。本来就没有说明的，不用再问一次。
#[tokio::test(flavor = "current_thread")]
async fn descriptions_are_not_blamed_for_what_somebody_said() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut e = app.engine(&svc)?;
    app.db.save_emoji_note(CRY.0, "流泪的青蛙", T)?;
    let here = listing(&[CRY]);
    e.handle_message(msg(1, "不收的话", &[]), T)?;
    let r = asking(e.start(100, &here, T)?);
    let r = asking(e.finish(r, refused(), T + 1.)?);
    let warned = |e: &mut Engine<'_>, step| -> rusqlite::Result<bool> {
        let Step::Send(mut out) = step else { panic!() };
        let sent = e.next_send(&mut out)?;
        e.acknowledge(&mut out, true)?;
        Ok(matches!(sent, Some(Outgoing::React { emoji, .. }) if emoji == "⚠️"))
    };
    let step = e.finish(r, refused(), T + 2.)?;
    assert!(warned(&mut e, step)?);
    let next = chat(&mut e, &svc, &here, msg(2, "在吗", &[]), T + 60.).await?;
    assert!(next.contains(":cry:〔流泪的青蛙〕"));
    e.handle_message(msg(3, "不收的话", &[]), T + 120.)?;
    let r = asking(e.start(100, &info(), T + 120.)?);
    let step = e.finish(r, refused(), T + 121.)?;
    assert!(warned(&mut e, step)?);
    Ok(())
}

/// 别人发的、这里没有的表情，它看得懂，但是点不了。
#[test]
fn an_emoji_from_another_server_is_not_used_as_a_reaction() -> Test {
    let app = App::new()?;
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    let info = listing(&[CRY, DANCE]);
    let word = json!({"type":"reply","messages":["在"]});
    for (n, (emoji, more, sent)) in [
        // 这里有的、普通的都照点。写法不太一样的也认。
        (":cry:", false, vec![":cry:"]),
        (":CRY:", false, vec![":CRY:"]),
        ("dance", false, vec!["dance"]),
        ("<:cry:11111>", false, vec!["<:cry:11111>"]),
        ("😂", false, vec!["😂"]),
        ("1️⃣", false, vec!["1️⃣"]),
        // 别处的、编出来的都不点。什么都没剩的，点个 👍 表示看到了。
        (":elsewhere:", false, vec!["👍"]),
        ("thumbsup", false, vec!["👍"]),
        ("<:elsewhere:11111>", false, vec!["👍"]),
        (":elsewhere:", true, vec!["在"]),
    ]
    .into_iter()
    .enumerate()
    {
        let at = T + 100. * n as f64;
        e.handle_message(
            msg(n as u64 + 1, "看 :elsewhere:", &[(77, "elsewhere")]),
            at,
        )?;
        let r = asking(e.start(100, &info, at)?);
        let mut actions = vec![json!({"type":"react","to":n + 1,"emoji":emoji})];
        actions.extend(more.then(|| word.clone()));
        assert_eq!(answer(&mut e, r, json!(actions), at + 1.)?, sent, "{emoji}");
        // 没点成的不留在记录里，不然它以为这个能用。
        let kept = app.stored(2 * n + 1)?;
        let kept_it = kept.contains("react");
        assert_eq!(kept_it, sent == [emoji], "{emoji}：{kept}");
        assert_eq!(kept.contains("在"), more, "{kept}");
    }
    Ok(())
}

/// 没人叫它的时候，点不成就算了。
#[test]
fn nothing_stands_in_for_a_reaction_nobody_waited_for() -> Test {
    let app = App::new()?;
    let mut e = Engine::new(&app.db, &app.cfg, None)?.with_roll(|| 0.);
    e.settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let mut m = msg(1, "闲聊 :elsewhere:", &[(77, "elsewhere")]);
    m.mentions_bot = false;
    e.handle_message(m, T)?;
    let r = asking(e.start(100, &listing(&[CRY]), T + 60.)?);
    let actions = json!([{"type":"react","to":1,"emoji":":elsewhere:"}]);
    assert!(answer(&mut e, r, actions, T + 61.)?.is_empty());
    Ok(())
}

#[test]
fn learning_what_an_emoji_shows_is_not_an_edit() -> Test {
    let app = App::new()?;
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    let first = msg(1, ":cry: 早", &[CRY]);
    e.handle_message(first.clone(), T)?;
    let r = asking(e.start(100, &info(), T)?);
    answer(&mut e, r, reply("早"), T + 1.)?;
    let before = app.stored(0)?;
    app.db.save_emoji_note(CRY.0, "流泪的青蛙", T)?;
    e.handle_edit(first, true, T + 5.)?;
    assert_eq!(app.stored(0)?, before);
    // 真的改过的，说明也跟着补上。
    e.handle_edit(msg(1, ":cry: 早安", &[CRY]), true, T + 6.)?;
    let edited = format!("甲：:cry:〔流泪的青蛙〕 早安 〔@你〕{EDITED_MARK}");
    let after = app.stored(0)?;
    assert!(after.contains(&edited), "{after}");
    // 补链接预览之类的更新也会再来一次，内容没变就不动。
    e.handle_edit(msg(1, ":cry: 早安", &[CRY]), true, T + 7.)?;
    assert_eq!(app.stored(0)?, after);
    // 一开始就认得的，同样的内容再来一次也不算改过。
    let known = msg(3, "晚安 :cry:", &[CRY]);
    e.handle_message(known.clone(), T + 30.)?;
    let r = asking(e.start(100, &info(), T + 30.)?);
    answer(&mut e, r, reply("晚安"), T + 31.)?;
    let before = app.stored(2)?;
    assert!(before.contains("晚安 :cry:〔流泪的青蛙〕"));
    e.handle_edit(known, true, T + 32.)?;
    assert_eq!(app.stored(2)?, before);
    // 还没说到就改了的，换成新用的表情。
    app.db.save_emoji_note(DANCE.0, "跳舞的猫", T)?;
    e.handle_message(msg(2, "等等 :cry:", &[CRY]), T + 60.)?;
    e.handle_edit(msg(2, "等等 :dance:", &[DANCE]), true, T + 61.)?;
    let r = asking(e.start(100, &info(), T + 62.)?);
    assert!(part(&r, true).contains("等等 :dance:〔跳舞的猫〕"));
    Ok(())
}

/// 连在一起的频道，那边没叫它的闲聊也带上说明。
#[test]
fn linked_channels_show_the_notes_too() -> Test {
    let app = App::new()?;
    let mut e = Engine::new(&app.db, &app.cfg, None)?;
    for (channel, guild_id) in [(100, 1), (200, 2)] {
        let place = ChannelPlace {
            guild_id,
            name: format!("频道{channel}"),
            public: true,
            ..Default::default()
        };
        e.set_place(channel, place, "某服")?;
    }
    e.link_channels(100, 200, T)?;
    app.db.save_emoji_note(CRY.0, "流泪的青蛙", T)?;
    let there = IncomingMessage {
        guild_id: 2,
        channel_id: 200,
        mentions_bot: false,
        ..msg(1, "那边 :cry:", &[CRY])
    };
    e.handle_message(there, T)?;
    e.handle_message(msg(2, "在吗", &[]), T + 1.)?;
    let r = asking(e.start(100, &info(), T + 1.)?);
    let all = json!(r.payload())["messages"].to_string();
    assert!(all.contains("那边 :cry:〔流泪的青蛙〕"), "{all}");
    Ok(())
}
