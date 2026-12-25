use super::*;

const MESSAGES: &str = "/channels/900/messages";

fn private_chat() -> Result<App, Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    *app.mock.answer.borrow_mut() =
        Some(json!({"actions":[{"type":"reply","messages":["第一条","第二条"]}]}));
    Ok(app)
}

/// 放行绑定、模型请求和历史写入前的成员查询，只暂停指定分段的投递检查。
async fn pause_before_send(app: &App, bot: &mut Client<'_>, already_sent: usize) -> Test {
    bot.event(event("MESSAGE_CREATE", dm(501)), app.at).await?;
    bot.tick(app.at + 12.).await?;
    for _ in 0..10 {
        app.mock
            .paused
            .interrupt("/guilds/1/members/11", bot.drain())
            .await?;
        let sent = app.mock.sent(MESSAGES).len();
        assert!(sent <= already_sent);
        if app.db.record_turns(900)?.len() == 2 && sent == already_sent {
            assert_eq!(app.mock.prompts.borrow().len(), 1);
            return Ok(());
        }
        app.mock.paused.release.notify_one();
    }
    panic!("投递前发生过多成员查询");
}

#[tokio::test(flavor = "current_thread")]
async fn valid_home_delivers_both_segments_once() -> Test {
    let app = private_chat()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    pause_before_send(&app, &mut bot, 1).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let out = app.mock.sent(MESSAGES);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["content"], "第一条");
    assert_eq!(out[1]["content"], "第二条");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn stale_positive_lookup_cannot_override_a_departure_during_delivery() -> Test {
    let app = private_chat()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    pause_before_send(&app, &mut bot, 0).await?;
    bot.event(
        event(
            "GUILD_MEMBER_REMOVE",
            json!({"guild_id":"1","user":{"id":"11"}}),
        ),
        now(),
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.sent(MESSAGES).is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn switching_home_during_delivery_check_cancels_the_old_reply() -> Test {
    let app = private_chat()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    pause_before_send(&app, &mut bot, 0).await?;
    let mut cmd = command(888);
    cmd["data"]["options"] = json!([{
        "name":"服务器", "type":1, "options":[{"name":"服务器","type":3,"value":"2"}]
    }]);
    bot.event(event("INTERACTION_CREATE", cmd), now()).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.sent(MESSAGES).is_empty());
    assert!(app.db.record_turns(900)?.is_empty());
    Ok(())
}

async fn withdraw_during_delivery(already_sent: usize) -> Test {
    let app = private_chat()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    pause_before_send(&app, &mut bot, already_sent).await?;
    let before = app.mock.sent(MESSAGES);
    if already_sent == 1 {
        assert_eq!(before[0]["content"], "第一条");
    }
    bot.event(
        event("MESSAGE_DELETE", json!({"channel_id":"900","id":"501"})),
        now(),
    )
    .await?;
    assert!(
        app.db
            .record_turns(900)?
            .iter()
            .all(|t| !t.content.to_string().contains("私信问题"))
    );
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.mock.sent(MESSAGES), before);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_the_dm_during_delivery_check_cancels_the_entire_reply() -> Test {
    withdraw_during_delivery(0).await
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_the_dm_during_second_check_stops_later_segments() -> Test {
    withdraw_during_delivery(1).await
}

/// 正在发的时候本人改了自己的私信设置：写好的两条照样发完，也不会再问一次模型。
#[tokio::test(flavor = "current_thread")]
async fn changing_personal_settings_does_not_cut_a_reply_short() -> Test {
    for options in [
        json!([{"name":"主动","type":1,"options":[{"name":"档位","type":3,"value":"low"}]}]),
        json!([{"name":"主动","type":1,"options":[{"name":"档位","type":3,"value":"off"}]}]),
    ] {
        let app = private_chat()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        pause_before_send(&app, &mut bot, 1).await?;
        let mut cmd = command(889);
        cmd["data"]["options"] = options;
        bot.event(event("INTERACTION_CREATE", cmd), now()).await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert_eq!(app.mock.sent(MESSAGES).len(), 2);
        assert_eq!(app.mock.prompts.borrow().len(), 1);
    }
    Ok(())
}
