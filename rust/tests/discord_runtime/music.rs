//! 点歌从 Discord 到辅助进程再回来。辅助进程、模型和搜索接口都是替身。
use super::*;
use dsbot::{
    engine::budget::Budget,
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
