//! 从网关消息回放到实际 POST 内容。模型只给出名字，不能自行扩大允许通知的名单。
use super::*;

const POSTS: &str = "/channels/100/messages";

fn app() -> Result<App, Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    Ok(app)
}

fn participant(mid: u64, uid: u64, name: &str) -> Value {
    let mut msg = message(mid, "我也在这儿");
    msg["author"] = json!({"id":uid.to_string(),"username":name});
    msg["mentions"] = json!([]);
    msg
}

async fn ask(app: &App, bot: &mut Client<'_>, mid: u64, texts: &[&str]) -> Test {
    *app.mock.answer.borrow_mut() = Some(json!({"actions":[{"type":"reply","messages":texts}]}));
    bot.event(
        event("MESSAGE_CREATE", message(mid, "<@999> 帮我招呼一下大家")),
        now(),
    )
    .await?;
    Ok(())
}

fn check_allowed(post: &Value, users: &[&str]) {
    assert_eq!(post["allowed_mentions"]["parse"], json!([]));
    assert_eq!(post["allowed_mentions"]["roles"], json!([]));
    assert_eq!(post["allowed_mentions"]["users"], json!(users));
}

#[tokio::test(flavor = "current_thread")]
async fn only_a_named_participant_is_pinged_and_reply_reference_is_preserved() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let mut rain = participant(701, 12, "rain");
    rain["member"] = json!({"nick":"小雨"});
    bot.event(event("MESSAGE_CREATE", rain), app.at).await?;
    ask(
        &app,
        &mut bot,
        702,
        &["@小雨 请来 #茶室 一起聊", "@小雨 你看呢？"],
    )
    .await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["content"], "<@12> 请来 <#100> 一起聊");
    assert_eq!(posts[0]["message_reference"]["message_id"], "702");
    assert_eq!(posts[0]["allowed_mentions"]["replied_user"], true);
    check_allowed(&posts[0], &["12"]);
    check_allowed(&posts[1], &[]);
    assert_eq!(posts[1]["allowed_mentions"]["replied_user"], false);

    // 下一轮仍处在同一人的提醒冷却期。
    ask(&app, &mut bot, 703, &["@小雨 今天有空吗？"]).await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), 3);
    check_allowed(&posts[2], &[]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn round_limit_spans_messages_and_raw_ids_cannot_request_notifications() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    for (uid, name) in [
        (12, "小雨"),
        (13, "小雪"),
        (14, "小风"),
        (15, "小云"),
        (16, "everyone"),
        (17, "here"),
        (123, "小星"),
    ] {
        bot.event(
            event("MESSAGE_CREATE", participant(700 + uid, uid, name)),
            app.at,
        )
        .await?;
    }
    ask(
        &app,
        &mut bot,
        850,
        &[
            "@everyone @here <@123> <@!123> <@&66> @小雨 @小雪 看看",
            "@小雨 @小风 @小云 一起来吧",
        ],
    )
    .await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), 2);
    check_allowed(&posts[0], &["12", "13"]);
    for raw in ["<@123>", "<@!123>", "<@&66>"] {
        assert!(!posts[0]["content"].as_str().unwrap().contains(raw));
    }
    check_allowed(&posts[1], &["14"]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn ambiguous_names_deleted_messages_bots_and_other_rooms_remain_plain() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut r = policy();
    r.channels.push(101);
    let mut bot = app.online(&svc, r).await?;
    bot.event(
        event(
            "CHANNEL_UPDATE",
            json!({"id":"101","guild_id":"1","name":"茶室"}),
        ),
        app.at,
    )
    .await?;
    bot.event(
        event("MESSAGE_CREATE", participant(711, 17, "小星")),
        app.at - 86400.,
    )
    .await?;
    for (uid, name) in [
        (12, "小雨"),
        (13, "小雨"),
        (14, "小雪"),
        (15, "小风"),
        (16, "小云"),
    ] {
        let mut msg = participant(700 + uid, uid, name);
        match uid {
            15 => msg["author"]["bot"] = true.into(),
            16 => msg["channel_id"] = "101".into(),
            _ => {}
        }
        bot.event(event("MESSAGE_CREATE", msg), app.at).await?;
    }
    bot.event(
        event(
            "MESSAGE_DELETE",
            json!({"id":"714","channel_id":"100","guild_id":"1"}),
        ),
        app.at + 1.,
    )
    .await?;
    let text = "@小雨 @小雪 @小风 @小云 @小星 在 #茶室 吗？";
    ask(&app, &mut bot, 720, &[text]).await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["content"], text);
    check_allowed(&posts[0], &[]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn another_person_taking_the_same_name_does_not_retarget_a_queued_reply() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", participant(701, 12, "小雨")),
        app.at,
    )
    .await?;
    ask(&app, &mut bot, 702, &["@小雨 早"]).await?;
    bot.drain().await?;
    ask(&app, &mut bot, 703, &["@小雨 明天见"]).await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    bot.event(
        event(
            "MESSAGE_DELETE",
            json!({"guild_id":"1","channel_id":"100","id":"701"}),
        ),
        now(),
    )
    .await?;
    bot.event(event("MESSAGE_CREATE", participant(704, 13, "小雨")), now())
        .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    for post in &app.mock.sent(POSTS)[1..] {
        check_allowed(post, &[]);
        assert!(!post["content"].as_str().unwrap().contains("<@"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn channel_hidden_while_waiting_for_rest_is_never_linked() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut r = policy();
    r.channels.push(101);
    let mut bot = app.online(&svc, r).await?;
    bot.event(
        event(
            "CHANNEL_UPDATE",
            json!({"id":"101","guild_id":"1","name":"侧厅"}),
        ),
        app.at,
    )
    .await?;
    ask(&app, &mut bot, 729, &["先去 #侧厅 吧"]).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS)[0]["content"], "先去 <#101> 吧");
    ask(&app, &mut bot, 730, &["请到 #侧厅 来"]).await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    let hide = json!({"id":"101","guild_id":"1","permission_overwrites":[{"id":"1","type":0,"deny":"1024","allow":"0"}]});
    bot.event(event("CHANNEL_UPDATE", hide), now()).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    ask(&app, &mut bot, 731, &["另约 #侧厅 吧"]).await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.last().unwrap()["content"], "另约 #侧厅 吧");
    assert!(
        posts[1..]
            .iter()
            .all(|post| !post["content"].as_str().unwrap().contains("<#101>"))
    );
    Ok(())
}

/// 重启以后，记录里说过话的人照样 @ 得到。刚说过话的同名的人优先，早先就同名的不猜。
#[tokio::test(flavor = "current_thread")]
async fn people_in_the_record_can_be_mentioned_after_a_restart() -> Test {
    let app = app()?;
    let svc = app.services();
    {
        let mut bot = app.online(&svc, policy()).await?;
        for (mid, uid, name) in [
            (601, 12, "小雨"),
            (602, 13, "阿光"),
            (603, 14, "双胞胎"),
            (604, 15, "双胞胎"),
        ] {
            bot.event(event("MESSAGE_CREATE", participant(mid, uid, name)), app.at)
                .await?;
        }
        ask(&app, &mut bot, 605, &["都来啦"]).await?;
        bot.drain().await?;
    }
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", participant(611, 16, "阿光")), now())
        .await?;
    ask(&app, &mut bot, 612, &["@小雨 @阿光 @双胞胎 吃饭"]).await?;
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    let last = posts.last().unwrap();
    assert_eq!(last["content"], "<@12> <@16> @双胞胎 吃饭");
    check_allowed(last, &["12", "16"]);
    Ok(())
}
