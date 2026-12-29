//! 点歌从 Discord 到辅助进程再回来。辅助进程、模型和搜索接口都是替身。
use super::*;
use dsbot::{
    actions::MusicOp,
    engine::budget::Budget,
    settings::Scope,
    voice::{Ask, Place, Voice},
};
use tokio::sync::mpsc;

const POSTS: &str = "/channels/100/messages";

struct Helper {
    voice: Voice,
    inbox: mpsc::Receiver<Value>,
}
impl Helper {
    fn new() -> Self {
        let (worker, inbox) = mpsc::channel(64);
        let voice = Voice::attached(999, worker, mpsc::channel(8).0, mpsc::channel(8).0);
        Self { voice, inbox }
    }
    /// 等 bot 把这种消息交过来。
    async fn next(&mut self, bot: &mut Client<'_>, op: &str) -> Value {
        let work = async {
            loop {
                if let Some(msg) = self.last(op) {
                    break msg;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
            msg = timeout(Duration::from_secs(5), work) => msg.expect(op),
        }
    }
    /// 上一条发给辅助进程的这种消息。
    fn last(&mut self, op: &str) -> Option<Value> {
        std::iter::from_fn(|| self.inbox.try_recv().ok())
            .filter(|m| m["op"] == op)
            .last()
    }
}
fn from_helper(data: Value) -> Event {
    event("VOICE_WORKER", data)
}
/// /ds-music，填不填歌名。
fn slash(id: u64, song: Option<&str>) -> Event {
    let songs = song.map(|s| json!({"name":"歌","type":3,"value":s}));
    let mut e = command(id);
    e["type"] = 2.into();
    e["data"] = json!({"name":"ds-music","options":songs.into_iter().collect::<Vec<_>>()});
    event("INTERACTION_CREATE", e)
}
/// 在播放面板上点、选，或者交弹窗。
fn tap(id: u64, kind: u64, data: Value) -> Event {
    let mut e = command(id);
    e["type"] = kind.into();
    e["data"] = data;
    event("INTERACTION_CREATE", e)
}
/// 正在放《晴天》，后面排着《稻香》。
fn playing() -> Value {
    json!({"place":"客厅","playing":true,"paused":false,"queued":1,"text":"正在放：《晴*天》",
        "songs":[["正在放：晴天（小明 点的）","id:1"],["1. 稻香（小红 点的）","id:2"]]})
}
fn callback(app: &App, id: u64) -> Vec<Value> {
    app.mock
        .sent(&format!("/interactions/{id}/test-callback/callback"))
}
/// 换掉的那些面板，先后顺序。
fn updates(app: &App) -> Vec<Value> {
    let calls = app.mock.calls.borrow();
    let edits = calls.iter().filter(|c| c[0] == "PATCH");
    edits
        .map(|c| {
            assert_eq!(c[1], "/webhooks/999/test-callback/messages/@original");
            let shown = json!({"type":7,"data":c[2]});
            support::check(&shown);
            shown
        })
        .collect()
}
/// 小明（11）在语音频道 150 里。
fn listening() -> Value {
    let mut g = guild(1);
    let voice = json!({"id":"150","type":2,"name":"客厅","permission_overwrites":[]});
    g["channels"].as_array_mut().unwrap().push(voice);
    g["voice_states"] = json!([{"user_id":"11","channel_id":"150"}]);
    g
}

#[tokio::test(flavor = "current_thread")]
async fn a_slash_request_searches_with_the_guild_quota_and_shows_the_result_to_everyone() -> Test {
    let mut app = App::new()?;
    app.cfg.pricing.search_per_1000 = 1000.;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    bot.event(slash(801, Some("晴天")), now()).await?;
    // 先回“正在想”，请求已经交给辅助进程。
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(callback(&app, 801), [json!({"type":5})]);
    assert_eq!(msg["round"], false);
    let item = &msg["items"][0];
    assert_eq!(
        (&item["op"], &item["query"]),
        (&json!("play"), &json!("晴天"))
    );
    assert_eq!(item["user_id"], 11);
    // 没有「连接」权限：说清楚原因，不去白等。
    assert_eq!(item["voice"]["name"], "客厅");
    assert!(
        item["voice"]["problem"]
            .as_str()
            .unwrap()
            .contains("我没有进「客厅」的权限")
    );

    let ask =
        json!({"op":"search","key":9,"guild_id":1,"channel_id":100,"user_id":11,"query":"晴天"});
    bot.event(from_helper(ask), now()).await?;
    let found = helper.next(&mut bot, "found").await;
    assert_eq!(found["key"], 9);
    assert_eq!(
        found["results"],
        json!([[
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "周杰伦《晴天》"
        ]])
    );
    let day = Budget::new(&app.db, &app.cfg)?.day(now())?;
    let row: (String, f64) = app.db.connection().query_row(
        "SELECT outcome,cost FROM usage WHERE kind='search' AND day=?",
        [&day],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(row, ("music".into(), 1.));

    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴*天》"],
        "board":playing(),"added":"id:1","outside":false});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let shown = updates(&app).remove(0);
    assert_eq!(support::text(&shown), "开始播放：《晴\\*天》");
    // 点错了能马上删，删的是刚点的那首。
    let undo = support::button(&shown, "点错了，删掉")["custom_id"].clone();
    let taken = tap(803, 3, support::press(undo.as_str().unwrap()));
    bot.event(taken, now()).await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(msg["items"][0]["op"], "remove");
    assert_eq!(msg["items"][0]["targets"], json!(["id:1"]));
    let done = json!({"op":"done","key":msg["key"],"texts":["跳过了《晴*天》"],
        "board":playing(),"added":null,"outside":false});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    assert_eq!(callback(&app, 803), [json!({"type":6})]);
    let after = updates(&app).remove(1);
    assert_eq!(support::text(&after), "跳过了《晴\\*天》");
    let names: Vec<_> = support::buttons(&after).iter().map(|b| b.1).collect();
    assert_eq!(names, ["播放面板"]);
    Ok(())
}

/// 播放面板大家都看得到、都能点。谁做了什么写在上面，只和他有关的话单独告诉他。
#[tokio::test(flavor = "current_thread")]
async fn everyone_shares_one_player_card() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    bot.event(slash(810, None), now()).await?;
    let look = helper.next(&mut bot, "board").await;
    let board = |key: &Value| from_helper(json!({"op":"done","key":key,"board":playing()}));
    bot.event(board(&look["key"]), now()).await?;
    bot.drain().await?;
    let card = callback(&app, 810).remove(0);
    support::check_seen_by(&card, true);
    support::check_guide("/ds-music", &card);
    let text = support::text(&card);
    assert!(text.contains("### 正在放歌") && text.contains("正在放：《晴\\*天》"));

    // 切歌：删的是面板上写着的那首，两个人一起点也只切一首。
    let skip = support::button(&card, "切歌")["custom_id"]
        .as_str()
        .unwrap();
    bot.event(tap(811, 3, support::press(skip)), now()).await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(msg["items"][0]["op"], "remove");
    assert_eq!(msg["items"][0]["targets"], json!(["id:1"]));
    let done = |key: &Value, text: &str, outside: bool| {
        from_helper(json!({"op":"done","key":key,"texts":[text],
            "board":playing(),"added":null,"outside":outside}))
    };
    bot.event(done(&msg["key"], "跳过了《晴天》", false), now())
        .await?;
    bot.drain().await?;
    assert_eq!(callback(&app, 811), [json!({"type":6})]);
    let shown = updates(&app).remove(0);
    assert!(support::text(&shown).contains("**小明**：跳过了《晴天》"));

    // 他不在它放歌的语音频道里：只跟他说，面板不动。
    let drop = support::option(&card, "1. 稻香");
    bot.event(tap(812, 3, support::pick(drop.0, drop.1)), now())
        .await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(msg["items"][0]["targets"], json!(["id:2"]));
    let why = "要在我放歌的「客厅」里才能操作";
    bot.event(done(&msg["key"], why, true), now()).await?;
    bot.drain().await?;
    let only_you = app.mock.sent("/webhooks/999/test-callback");
    assert_eq!(only_you.len(), 1);
    assert_eq!(
        (&only_you[0]["content"], &only_you[0]["flags"]),
        (&json!(why), &json!(64))
    );
    assert_eq!(updates(&app).len(), 1);

    // 点一首：弹出框来写歌名，找的时候面板上先写着。
    let ask = support::button(&card, "点一首")["custom_id"]
        .as_str()
        .unwrap();
    bot.event(tap(813, 3, support::press(ask)), now()).await?;
    let form = callback(&app, 813).remove(0);
    support::check(&form);
    bot.event(tap(814, 5, support::fill(&form, &["稻_香"])), now())
        .await?;
    let look = helper.next(&mut bot, "board").await;
    bot.event(board(&look["key"]), now()).await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(msg["items"][0]["query"], "稻_香");
    let looking = support::text(&updates(&app)[1]);
    assert!(
        looking.contains("**小明** 点了「稻\\_香」，正在找……"),
        "{looking}"
    );
    bot.event(done(&msg["key"], "加进队列了：《稻香》", false), now())
        .await?;
    bot.drain().await?;
    assert_eq!(callback(&app, 814), [json!({"type":6})]);
    let shown = updates(&app).remove(2);
    assert!(support::text(&shown).contains("**小明**：加进队列了：《稻香》"));
    assert!(app.mock.sent(POSTS).is_empty() && app.mock.prompts.borrow().is_empty());
    Ok(())
}

/// 面板上只有现在办得到的事：没在放就没有切歌，第一首还在下载就按不了暂停。
#[tokio::test(flavor = "current_thread")]
async fn the_card_offers_only_what_can_be_done_now() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    let one = json!([["正在放：晴天（小明 点的）", "id:1"]]);
    let two = json!([
        ["正在放：晴天（小明 点的）", "id:1"],
        ["1. 稻香（小红 点的）", "id:2"]
    ]);
    // 在哪里、放着没有、暂停没有、后面几首、能删的 → 标题、按钮、有没有删歌的选单
    let cases = [
        (
            json!([null, false, false, 0, []]),
            "没在放歌",
            "点一首 刷新",
            false,
        ),
        (
            json!(["客厅", false, false, 0, []]),
            "没在放歌",
            "点一首 刷新 让它离开",
            false,
        ),
        (
            json!(["客厅", false, false, 1, one]),
            "马上开始放",
            "(暂停) 切歌 停止 点一首 刷新",
            false,
        ),
        (
            json!(["客厅", true, false, 0, one]),
            "正在放歌",
            "暂停 切歌 停止 点一首 刷新",
            false,
        ),
        (
            json!(["客厅", true, true, 1, two]),
            "暂停中",
            "继续 切歌 清空后面的 停止 点一首 刷新",
            true,
        ),
    ];
    for (n, (state, title, buttons, menu)) in cases.into_iter().enumerate() {
        let id = 840 + n as u64;
        bot.event(slash(id, None), now()).await?;
        let look = helper.next(&mut bot, "board").await;
        let board = json!({"place":state[0],"playing":state[1],"paused":state[2],
            "queued":state[3],"songs":state[4],"text":"正在放：《晴天》"});
        let done = json!({"op":"done","key":look["key"],"board":board});
        bot.event(from_helper(done), now()).await?;
        bot.drain().await?;
        let card = callback(&app, id).remove(0);
        support::check_seen_by(&card, true);
        assert!(support::text(&card).starts_with(&format!("### {title}\n")));
        let shown: Vec<_> = (support::buttons(&card).iter())
            .map(|b| match b.2["disabled"] == true {
                true => format!("({})", b.1),
                false => b.1.to_owned(),
            })
            .collect();
        assert_eq!(shown.join(" "), buttons, "{title}");
        assert_eq!(!support::options(&card).is_empty(), menu, "{title}");
    }
    Ok(())
}

/// Discord 没收下这次点击，就什么都不做。点歌的程序中途断了，只告诉点的人，大家看的面板不动。
#[tokio::test(flavor = "current_thread")]
async fn a_lost_click_does_nothing_and_a_lost_helper_is_told_in_private() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    let pause = || support::press("p8song:pause");
    app.mock
        .refuse("/interactions/850/test-callback/callback", &[404]);
    bot.event(tap(850, 3, pause()), now()).await?;
    bot.drain().await?;
    assert!(helper.last("request").is_none());
    bot.event(tap(851, 3, pause()), now()).await?;
    helper.next(&mut bot, "request").await;
    helper
        .voice
        .observe("VOICE_WORKER_EXIT", &Value::Null, now());
    bot.drain().await?;
    let told = app.mock.sent("/webhooks/999/test-callback");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["flags"], 64);
    assert!(told[0].to_string().contains("点歌的程序出错了"), "{told:?}");
    assert!(updates(&app).is_empty());
    Ok(())
}

/// 辅助进程一句结果都没带回来：每件事都当没办成，模型不会以为办好了。
#[tokio::test(flavor = "current_thread")]
async fn an_empty_answer_from_the_helper_counts_as_a_failure() {
    let mut helper = Helper::new();
    helper.voice.observe("GUILD_CREATE", &listening(), now());
    let asks = [MusicOp::Pause, MusicOp::Clear].map(|op| Ask {
        user: 11,
        name: "小明".into(),
        said: String::new(),
        op,
    });
    let answer = helper.voice.request(1, 100, &asks);
    let key = helper.last("request").unwrap()["key"].clone();
    let done = json!({"op":"done","key":key,"texts":[]});
    helper.voice.observe("VOICE_WORKER", &done, now());
    assert_eq!(answer.await, ["点歌的时候出错了"; 2]);
}

/// 不在语音频道里就不用白等：点歌前先说一声。看面板谁都可以。
#[tokio::test(flavor = "current_thread")]
async fn adding_a_song_needs_a_voice_channel_and_a_dead_helper_says_so() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    let ask = support::press("p8song:ask");
    for (iid, press) in [(820, slash(820, Some("晴天"))), (821, tap(821, 3, ask))] {
        bot.event(press, now()).await?;
        let refused = callback(&app, iid).remove(0);
        assert_eq!(refused["data"]["flags"], 64);
        assert!(refused.to_string().contains("先进一个语音频道再点歌"));
    }
    assert!(helper.last("request").is_none());
    // 旧面板上认不出来的按钮。
    for (iid, id) in [(822, "p8song:play"), (823, "p8song:胡说")] {
        bot.event(tap(iid, 3, support::press(id)), now()).await?;
        assert!(callback(&app, iid)[0].to_string().contains("已经失效了"));
    }
    helper
        .voice
        .observe("VOICE_WORKER_EXIT", &Value::Null, now());
    bot.event(slash(824, None), now()).await?;
    bot.drain().await?;
    let sorry = callback(&app, 824).remove(0);
    assert_eq!(sorry["data"]["flags"], 64);
    assert!(sorry.to_string().contains("点歌的程序出错了"), "{sorry}");
    Ok(())
}

/// 管理员不让它在这里说话了：不能再点歌，和它一起听歌的人还能叫停。
#[tokio::test(flavor = "current_thread")]
async fn listeners_can_still_stop_it_in_a_closed_channel() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    let mut here = listening();
    let states = here["voice_states"].as_array_mut().unwrap();
    states.push(json!({"user_id":"999","channel_id":"150"}));
    bot.event(event("GUILD_CREATE", here), now()).await?;
    (bot.engine.settings).set(Scope::Guild(1), "enabled", &json!(false))?;
    let skip = support::press("p8song:skip:1");
    for (iid, press) in [(830, slash(830, Some("晴天"))), (831, tap(831, 3, skip))] {
        bot.event(press, now()).await?;
        let refused = callback(&app, iid).remove(0);
        assert!(refused.to_string().contains("不在它回应的区域里"));
    }
    bot.event(slash(832, None), now()).await?;
    let look = helper.next(&mut bot, "board").await;
    let board = json!({"op":"done","key":look["key"],"board":playing()});
    bot.event(from_helper(board), now()).await?;
    bot.drain().await?;
    let card = callback(&app, 832).remove(0);
    support::check(&card);
    let names: Vec<_> = support::buttons(&card).iter().map(|b| b.1).collect();
    assert_eq!(names, ["停止，离开语音频道"]);
    let stop = support::buttons(&card)[0].2["custom_id"].as_str().unwrap();
    bot.event(tap(833, 3, support::press(stop)), now()).await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(msg["items"][0]["op"], "stop");
    let done = json!({"op":"done","key":msg["key"],"texts":["停了，我先离开语音频道"],
        "board":{"place":null,"playing":false,"paused":false,"queued":0,"text":"","songs":[]},
        "added":null,"outside":false});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let shown = updates(&app).remove(0);
    assert_eq!(support::text(&shown), "停了，我先离开语音频道");
    // 不一起听的人，看也看不了。
    let mut other = command(834);
    other["type"] = 2.into();
    other["data"] = json!({"name":"ds-music"});
    other["member"]["user"]["id"] = "12".into();
    bot.event(event("INTERACTION_CREATE", other), now()).await?;
    assert!(
        callback(&app, 834)[0]
            .to_string()
            .contains("不在它回应的区域里")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn the_daily_limit_and_a_disabled_channel_are_explained() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    let scope = dsbot::settings::Scope::Guild(1);
    bot.engine
        .settings
        .set(scope, "daily_search_limit", &json!(0))?;
    let ask =
        json!({"op":"search","key":9,"guild_id":1,"channel_id":100,"user_id":11,"query":"晴天"});
    bot.event(from_helper(ask.clone()), now()).await?;
    let found = helper.last("found").unwrap();
    assert!(
        found["refused"]
            .as_str()
            .unwrap()
            .contains("每日搜索次数上限是 0")
    );

    // 换一首的提示直接发到点歌的频道，外来的歌名不能改版式。
    let say = json!({"op":"say","channel_id":100,"text":"🎵 现在放：《_甲_》"});
    bot.event(from_helper(say.clone()), now()).await?;
    bot.drain().await?;
    assert_eq!(
        app.mock.sent(POSTS)[0]["content"],
        "🎵 现在放：《\\_甲\\_》"
    );

    bot.engine.settings.set(scope, "enabled", &json!(false))?;
    bot.event(from_helper(say), now()).await?;
    bot.event(from_helper(ask), now()).await?;
    assert_eq!(helper.last("found").unwrap()["refused"], "这里不能点歌");
    bot.event(slash(802, None), now()).await?;
    bot.drain().await?;
    let refused = callback(&app, 802);
    assert!(refused[0].to_string().contains("不在它回应的区域里"));
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn the_model_asks_for_a_song_and_answers_with_what_really_happened() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    helper.voice.set_places(
        1,
        vec![Place {
            id: 150,
            name: "客厅".into(),
            ..Default::default()
        }],
    );
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    let playing = json!({"op":"status","guild_id":1,"text":"语音频道「客厅」正在放：《稻香》"});
    bot.event(from_helper(playing), now()).await?;
    *app.mock.answer.borrow_mut() = Some(json!({"actions":[
        {"type":"music","op":"queue"},{"type":"music","op":"play","query":"晴天"}]}));
    bot.event(
        event(
            "MESSAGE_CREATE",
            message(810, "<@999> 放首晴天，再看看队列"),
        ),
        now(),
    )
    .await?;
    let msg = helper.next(&mut bot, "request").await;
    let ops: Vec<_> = msg["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["op"])
        .collect();
    assert_eq!(ops, ["play", "queue"], "看队列放在最后");
    assert_eq!(msg["round"], true);
    let done = json!({"op":"done","key":msg["key"],"texts":["加进队列了：《晴天》","正在放：《稻香》；1. 《晴天》"]});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 2);
    let first = prompts[0].to_string();
    assert!(first.contains("（现在语音频道「客厅」正在放：《稻香》）"));
    assert!(first.contains("B站"), "提示词要说能放什么");
    let second = prompts[1].to_string();
    assert!(second.contains("（点歌：加进队列了：《晴天》）"));
    assert!(second.contains("1. 《晴天》"));
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_song_asked_for_in_an_ongoing_chat_is_really_requested() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    helper.voice.set_places(
        1,
        vec![Place {
            id: 150,
            name: "客厅".into(),
            ..Default::default()
        }],
    );
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    bot.engine
        .settings
        .set(Scope::Guild(1), "proactive", &json!(true))?;
    let call = event("MESSAGE_CREATE", message(820, "<@999> 在吗"));
    bot.event(call, app.at).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    // 接着聊，没有 @ 它。它这时候说点了也没用，要真的去点。
    let mut plain = message(821, "进语音频道放首晴天吧");
    plain["mentions"] = json!([]);
    bot.event(event("MESSAGE_CREATE", plain), app.at + 80.)
        .await?;
    let play = json!({"type":"music","op":"play","query":"晴天"});
    app.mock.answers.borrow_mut().extend([
        json!({"actions":[play, {"type":"reply","messages":["歌点了，等它起"]}]}),
        json!({ "actions": [play] }),
    ]);
    bot.tick(app.at + 90.).await?;
    let msg = helper.next(&mut bot, "request").await;
    assert_eq!(app.mock.prompts.borrow().len(), 3);
    assert_eq!(app.mock.sent(POSTS).len(), 1, "还没办的事不能说办了");
    assert_eq!(msg["items"][0]["user_id"], 11);
    assert_eq!(msg["items"][0]["query"], "晴天");
    assert_eq!(msg["items"][0]["voice"]["name"], "客厅");
    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴天》"]});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["message_reference"]["message_id"], "821");
    assert!(
        app.mock.prompts.borrow()[3]
            .to_string()
            .contains("（点歌：开始播放：《晴天》）")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn songs_in_that_round_are_asked_for_by_the_one_who_said_it() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    bot.engine
        .settings
        .set(Scope::Guild(1), "proactive", &json!(true))?;
    let call = event("MESSAGE_CREATE", message(830, "<@999> 在吗"));
    bot.event(call, app.at).await?;
    bot.drain().await?;
    // #2 小明在语音频道里。#3 小红不在，她让它放歌，按叫了它重来一轮。
    for (mid, user, text) in [(831, "11", "哈哈"), (832, "12", "放首晴天")] {
        let mut plain = message(mid, text);
        plain["mentions"] = json!([]);
        plain["author"] = json!({"id":user,"username":"群友"});
        bot.event(event("MESSAGE_CREATE", plain), app.at + 80.)
            .await?;
    }
    let play = |to: i32| json!({"type":"music","op":"play","query":"晴天","to":to});
    // 重来的那一轮里，写明是谁就算谁的，没写就算她的。
    app.mock.answers.borrow_mut().extend([
        json!({ "actions": [play(3)] }),
        // 停歌没写是谁要的，旁边又有别人说话：不停。
        json!({"actions":[{"type":"music","op":"stop"}, play(2), {"type":"music","op":"play","query":"稻香"}]}),
    ]);
    bot.tick(app.at + 90.).await?;
    let msg = helper.next(&mut bot, "request").await;
    let items = msg["items"].as_array().unwrap();
    let users: Vec<_> = items.iter().map(|i| i["user_id"].clone()).collect();
    assert_eq!(users, [11, 12]);
    // 各看各的语音频道，不会借旁人的。
    assert!(items[0]["voice"].is_object() && items[1]["voice"].is_null());
    Ok(())
}

/// 网络悄悄断过，语音也要重新连。Discord 叫主网关重连的时候，语音没事，不打断。
#[tokio::test(flavor = "current_thread")]
async fn the_helper_hears_that_the_network_went_silent() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    for silent in [false, true] {
        let lost = event("DISCONNECTED", json!({"silent": silent}));
        bot.event(lost, now()).await?;
        assert_eq!(helper.last("stale").is_some(), silent);
    }
    Ok(())
}

/// 歌已经点了，还没告诉他。这时连通的频道删了条不相干的消息，照常说一声。
/// 这里关了功能、这一轮不能接着用了，也要加个 ⚠️。都不能再点一遍。
async fn interrupted_song(change: &str, retrying: bool) -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    helper.voice.set_places(
        1,
        vec![Place {
            id: 150,
            name: "客厅".into(),
            ..Default::default()
        }],
    );
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("GUILD_CREATE", listening()), now()).await?;
    bot.engine.link_channels(100, 200, now())?;
    let mut other = message(600, "周六去爬山吗");
    other["channel_id"] = "200".into();
    other["guild_id"] = "2".into();
    other["mentions"] = json!([]);
    bot.event(event("MESSAGE_CREATE", other), now()).await?;
    *app.mock.answer.borrow_mut() =
        Some(json!({"actions":[{"type":"music","op":"play","query":"晴天"}]}));
    let ask = message(830, "<@999> 放首晴天");
    bot.event(event("MESSAGE_CREATE", ask), now()).await?;
    let msg = helper.next(&mut bot, "request").await;
    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴天》"]});
    let outage = json!({"id":"1","unavailable":true});
    if retrying {
        // 第二次请求碰上 503，正等着重试。
        app.mock.response.replace(Some((503, json!({}))));
        bot.event(from_helper(done.clone()), now()).await?;
        let work = timeout(Duration::from_millis(500), bot.drain());
        assert!(work.await.is_err());
    } else if change == "关了功能" {
        // 服务器正好出故障，第二次请求等着恢复。
        bot.event(event("GUILD_DELETE", outage), now()).await?;
        bot.event(from_helper(done.clone()), now()).await?;
        bot.drain().await?;
    }
    if change == "删了消息" {
        let gone = json!({"id":"600","channel_id":"200","guild_id":"2"});
        bot.event(event("MESSAGE_DELETE", gone), now()).await?;
    } else {
        let here = dsbot::settings::Scope::Guild(1);
        bot.engine.settings.set(here, "vision", &json!(false))?;
    }
    if !retrying {
        bot.event(event("GUILD_CREATE", listening()), now()).await?;
        bot.event(from_helper(done), now()).await?;
    }
    bot.drain().await?;
    for _ in 0..2 {
        bot.tick(now()).await?;
        bot.drain().await?;
    }
    let answered = change == "删了消息";
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), usize::from(answered));
    let calls = app.mock.calls.borrow();
    let warned = calls.iter().filter(|c| c[0] == "PUT").count();
    assert_eq!(warned, usize::from(!answered));
    assert!(helper.last("request").is_none(), "又点了一遍");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_song_is_still_answered_when_a_linked_message_is_deleted() -> Test {
    interrupted_song("删了消息", false).await
}

#[tokio::test(flavor = "current_thread")]
async fn a_song_is_still_answered_when_the_deletion_hits_a_retry() -> Test {
    interrupted_song("删了消息", true).await
}

#[tokio::test(flavor = "current_thread")]
async fn a_song_is_flagged_and_not_played_twice_when_the_retry_is_revoked() -> Test {
    interrupted_song("关了功能", true).await
}

#[tokio::test(flavor = "current_thread")]
async fn a_song_is_flagged_and_not_played_twice_after_an_outage() -> Test {
    interrupted_song("关了功能", false).await
}
