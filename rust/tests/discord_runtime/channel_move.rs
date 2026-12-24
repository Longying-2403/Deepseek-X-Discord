use super::*;
use dsbot::settings::Scope;

fn move_parent(category: u64) -> Event {
    event(
        "CHANNEL_UPDATE",
        json!({"guild_id":"1","id":"100","type":0,"parent_id":category.to_string()}),
    )
}

async fn disabled_move(cid: u64, in_flight: bool) -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut rules = policy();
    rules.channels.push(102);
    let mut bot = app.online(&svc, rules).await?;
    bot.engine
        .settings
        .set(Scope::Category(9), "enabled", &json!(false))?;
    bot.event(move_parent(8), app.at).await?;
    if cid == 102 {
        bot.event(
            event(
                "THREAD_CREATE",
                json!({"guild_id":"1","id":"102","parent_id":"100","name":"子区","type":11}),
            ),
            app.at,
        )
        .await?;
    }
    let mut mention = message(595, "<@999> 移动前的点名");
    mention["channel_id"] = cid.to_string().into();
    bot.event(event("MESSAGE_CREATE", mention), app.at).await?;
    assert_eq!(bot.engine.pending(cid).len(), 1);
    if in_flight {
        app.mock.paused.interrupt("model", bot.drain()).await?;
    }
    // 仅移动父频道。没有新消息替运行时修正缓存里的分类。
    bot.event(move_parent(9), app.at + 1.).await?;
    if in_flight {
        app.mock.paused.release.notify_one();
    }
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    let path = format!("/channels/{cid}/messages");
    assert!(app.mock.sent(&path).is_empty());
    assert_eq!(app.mock.prompts.borrow().len(), usize::from(in_flight));
    assert!(app.db.record_turns(cid as i64)?.is_empty());
    assert!(bot.engine.pending(cid).is_empty());
    // 重新开放后，已丢弃的输入不能被定时器或下一条点名带回来。
    bot.event(move_parent(8), now()).await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), usize::from(in_flight));
    let mut fresh = message(596, "<@999> 重新开放");
    fresh["channel_id"] = cid.to_string().into();
    bot.event(event("MESSAGE_CREATE", fresh), now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(&path).len(), 1);
    let latest = app.mock.prompts.borrow().last().unwrap().to_string();
    assert!(latest.contains("重新开放") && !latest.contains("移动前的点名"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn queued_mention_is_cancelled_when_channel_moves_to_disabled_category() -> Test {
    disabled_move(100, false).await
}

#[tokio::test(flavor = "current_thread")]
async fn in_flight_mention_is_not_retried_in_disabled_category() -> Test {
    disabled_move(100, true).await
}

#[tokio::test(flavor = "current_thread")]
async fn thread_follows_parent_into_disabled_category_without_thread_update() -> Test {
    disabled_move(102, true).await
}

#[tokio::test(flavor = "current_thread")]
async fn linked_channel_cannot_replay_a_mention_after_a_brief_disabled_move() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.engine
        .settings
        .set(Scope::Category(9), "enabled", &json!(false))?;
    bot.event(move_parent(8), app.at).await?;
    let key = bot.engine.link_channels(100, 200, app.at)?;
    bot.event(
        event("MESSAGE_CREATE", message(598, "<@999> 连通频道的旧输入")),
        app.at,
    )
    .await?;
    assert_eq!(bot.engine.pending(100).len(), 1);
    // 两次移动之间不执行 tick，禁用时便应清掉输入。
    bot.event(move_parent(9), app.at + 1.).await?;
    bot.event(move_parent(8), app.at + 2.).await?;
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert!(bot.engine.pending(100).is_empty());
    assert!(app.mock.prompts.borrow().is_empty());
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    assert!(app.db.record_turns(key)?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_channel_override_survives_move_into_disabled_category() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.engine
        .settings
        .set(Scope::Category(9), "enabled", &json!(false))?;
    bot.engine
        .settings
        .set(Scope::Category(9), "persona", &json!("新分类的例外频道"))?;
    bot.engine
        .settings
        .set(Scope::Channel(100), "enabled", &json!(true))?;
    bot.event(
        event("MESSAGE_CREATE", message(599, "<@999> 例外点名")),
        app.at,
    )
    .await?;
    bot.event(move_parent(9), app.at + 1.).await?;
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert!(
        app.mock.prompts.borrow()[0]
            .to_string()
            .contains("新分类的例外频道")
    );
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn queued_mention_uses_new_persona_after_move_between_enabled_categories() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    for (id, persona) in [(8, "移动前的人设"), (9, "移动后的人设")] {
        bot.engine
            .settings
            .set(Scope::Category(id), "persona", &json!(persona))?;
    }
    bot.event(move_parent(8), app.at).await?;
    bot.event(
        event("MESSAGE_CREATE", message(597, "<@999> 说句话")),
        app.at,
    )
    .await?;
    bot.event(move_parent(9), app.at + 1.).await?;
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    let payload = app.mock.prompts.borrow()[0].to_string();
    assert!(payload.contains("移动后的人设") && !payload.contains("移动前的人设"));
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    Ok(())
}
