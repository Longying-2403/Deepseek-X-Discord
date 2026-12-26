//! 点歌从 Discord 到辅助进程再回来。辅助进程、模型和搜索接口都是替身。
use super::*;
use dsbot::{
    engine::budget::Budget,
    settings::Scope,
    voice::{Place, Voice},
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
fn slash(id: u64, kind: u64, name: &str, value: Option<&str>) -> Value {
    let mut options = Vec::new();
    if let Some(v) = value {
        let mut option = json!({"name":"歌","type":3,"value":v});
        if kind == 4 {
            option["focused"] = true.into();
        }
        options.push(option);
    }
    let mut e = command(id);
    e["type"] = kind.into();
    e["data"] = json!({"name":"ds-music","options":[{"type":1,"name":name,"options":options}]});
    e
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
    bot.event(
        event("INTERACTION_CREATE", slash(801, 2, "播放", Some("晴天"))),
        now(),
    )
    .await?;
    // 先回“正在想”，请求已经交给辅助进程。
    let work = async {
        loop {
            if let Some(msg) = helper.last("request") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let msg = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = work => msg,
    };
    let callback = app.mock.sent("/interactions/801/test-callback/callback");
    assert_eq!(callback, [json!({"type":5})]);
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
    let found = async {
        loop {
            if let Some(msg) = helper.last("found") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let found = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = found => msg,
    };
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

    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴*天》"],"queued":0});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let calls = app.mock.calls.borrow();
    let shown = calls.iter().find(|c| c[0] == "PATCH").unwrap();
    assert_eq!(shown[1], "/webhooks/999/test-callback/messages/@original");
    assert_eq!(shown[2]["content"], "开始播放：《晴\\*天》");
    assert_eq!(shown[2]["allowed_mentions"], json!({"parse":[]}));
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
    bot.event(
        event("INTERACTION_CREATE", slash(802, 2, "切歌", None)),
        now(),
    )
    .await?;
    bot.drain().await?;
    let refused = app.mock.sent("/interactions/802/test-callback/callback");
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
    let work = async {
        loop {
            if let Some(msg) = helper.last("request") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let msg = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = work => msg,
    };
    let ops: Vec<_> = msg["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["op"])
        .collect();
    assert_eq!(ops, ["play", "queue"], "看队列放在最后");
    assert_eq!(msg["round"], true);
    let done = json!({"op":"done","key":msg["key"],"texts":["加进队列了：《晴天》","正在放：《稻香》；1. 《晴天》"],"queued":1});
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
    let work = async {
        loop {
            if let Some(msg) = helper.last("request") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let msg = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = timeout(Duration::from_secs(5), work) => msg?,
    };
    assert_eq!(app.mock.prompts.borrow().len(), 3);
    assert_eq!(app.mock.sent(POSTS).len(), 1, "还没办的事不能说办了");
    assert_eq!(msg["items"][0]["user_id"], 11);
    assert_eq!(msg["items"][0]["query"], "晴天");
    assert_eq!(msg["items"][0]["voice"]["name"], "客厅");
    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴天》"],"queued":0});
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
    let work = async {
        loop {
            if let Some(msg) = helper.last("request") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let msg = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = timeout(Duration::from_secs(5), work) => msg?,
    };
    let items = msg["items"].as_array().unwrap();
    let users: Vec<_> = items.iter().map(|i| i["user_id"].clone()).collect();
    assert_eq!(users, [11, 12]);
    // 各看各的语音频道，不会借旁人的。
    assert!(items[0]["voice"].is_object() && items[1]["voice"].is_null());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn removing_a_song_offers_the_queue_while_typing() -> Test {
    let app = App::new()?;
    let mut helper = Helper::new();
    let svc = app.services().with_voice(helper.voice.clone());
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("INTERACTION_CREATE", slash(820, 4, "删除", Some("晴"))),
        now(),
    )
    .await?;
    let msg = helper.last("choices").unwrap_or_else(|| json!(null));
    let asked = if msg.is_null() {
        let work = async {
            loop {
                if let Some(msg) = helper.last("choices") {
                    break msg;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
            msg = work => msg,
        }
    } else {
        msg
    };
    assert_eq!(asked["typed"], "晴");
    let done = json!({"op":"done","key":asked["key"],"choices":[["1. 晴天（小明 点的）","id:7"]]});
    bot.event(from_helper(done), now()).await?;
    bot.drain().await?;
    let shown = app.mock.sent("/interactions/820/test-callback/callback");
    assert_eq!(shown[0]["type"], 8);
    assert_eq!(shown[0]["data"]["choices"][0]["value"], "id:7");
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
    let work = async {
        loop {
            if let Some(msg) = helper.last("request") {
                break msg;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let msg = tokio::select! {
        done = bot.drain() => panic!("没等结果就结束了 {done:?}"),
        msg = work => msg,
    };
    let done = json!({"op":"done","key":msg["key"],"texts":["开始播放：《晴天》"],"queued":0});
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
