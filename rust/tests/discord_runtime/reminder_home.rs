use super::*;
use dsbot::{settings::Scope, store::reminders::ReminderScope};

const SECRET: &str = "原归属私信提醒 93025";
const CHANNEL: &str = "/channels/900/messages";

fn private_due(app: &App, at: f64, source: i64) -> rusqlite::Result<i64> {
    app.db.add_reminder(&Reminder {
        private: true,
        dm: true,
        channel_id: 900,
        guild_id: source,
        text: SECRET.into(),
        ..due(at)
    })
}

fn bound_app() -> Result<App, Box<dyn std::error::Error>> {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    Ok(app)
}

async fn switch_home(app: &App, bot: &mut Client<'_>, gid: i64) -> Test {
    let mut cmd = command(880 + gid as u64);
    cmd["data"]["options"] = json!([{"name":"服务器","type":1,"options":[
        {"name":"服务器","type":3,"value":gid.to_string()}
    ]}]);
    bot.event(event("INTERACTION_CREATE", cmd), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((gid, Some(900))));
    Ok(())
}

async fn next_dm_does_not_include_old_reminder(app: &App, bot: &mut Client<'_>) -> Test {
    bot.event(event("MESSAGE_CREATE", dm(569)), app.at + 3.)
        .await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 1);
    assert!(!prompts[0].to_string().contains(SECRET));
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    assert!(app.mock.sent("/channels/200/messages").is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn confirmed_reminder_follows_owner_and_same_dm_once_without_sharing_old_note() -> Test {
    let app = bound_app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let rid = private_due(&app, app.at, 1)?;
    switch_home(&app, &mut bot, 2).await?;
    // 原服已经离开，投递只可按当前归属核验。
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at)
        .await?;
    app.mock.calls.borrow_mut().clear();
    bot.tick(app.at + 2.).await?;
    bot.tick(app.at + 3.).await?;
    bot.drain().await?;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    let out = app.mock.sent(CHANNEL);
    assert_eq!(out.len(), 1);
    assert!(out[0]["content"].as_str().unwrap().contains(SECRET));
    assert_eq!(out[0]["allowed_mentions"]["users"], json!([]));
    assert_eq!(app.mock.calls.borrow()[0][1], "/guilds/2/members/11");
    let r = app.db.reminder(rid)?.unwrap();
    assert_eq!(r.guild_id, 1);
    assert_eq!(r.status, "done");
    next_dm_does_not_include_old_reminder(&app, &mut bot).await
}

#[tokio::test(flavor = "current_thread")]
async fn missed_old_private_reminder_does_not_enter_new_model_context() -> Test {
    let app = bound_app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let rid = private_due(&app, app.at - 7. * 3600., 1)?;
    switch_home(&app, &mut bot, 2).await?;
    bot.tick(app.at).await?;
    bot.drain().await?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "missed");
    assert!(app.mock.sent(CHANNEL).is_empty());
    next_dm_does_not_include_old_reminder(&app, &mut bot).await
}

#[tokio::test(flavor = "current_thread")]
async fn current_home_controls_private_reminders_even_if_the_source_guild_was_allowed() -> Test {
    let app = bound_app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let rid = private_due(&app, app.at, 2)?;
    bot.engine
        .settings
        .set(Scope::Guild(1), "dm", &json!(false))?;
    bot.tick(app.at + 2.).await?;
    bot.drain().await?;
    assert!(app.mock.calls.borrow().is_empty());
    bot.engine
        .settings
        .set(Scope::Guild(1), "dm", &json!(true))?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.tick(app.at + 3.).await?;
    bot.drain().await?;
    assert_eq!(app.mock.calls.borrow().len(), 1);
    assert!(app.mock.sent(CHANNEL).is_empty());
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
    *app.mock.primary.borrow_mut() = None;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(CHANNEL).len(), 1);
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn changing_home_while_verifying_or_waiting_for_rest_does_not_use_old_authorization() -> Test
{
    for path in ["/guilds/1/members/11", "before-message-post"] {
        let app = bound_app()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let rid = private_due(&app, app.at, 1)?;
        bot.tick(app.at + 2.).await?;
        app.mock.paused.interrupt(path, bot.drain()).await?;
        switch_home(&app, &mut bot, 2).await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(app.mock.sent(CHANNEL).is_empty());
        assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
        bot.tick(app.at + 4.).await?;
        bot.drain().await?;
        assert_eq!(app.mock.sent(CHANNEL).len(), 1);
        assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_private_authorization_stops_posts_in_the_rest_queue() -> Test {
    for change in [
        event(
            "GUILD_MEMBER_REMOVE",
            json!({"guild_id":"1","user":{"id":"11"}}),
        ),
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        event("DISCONNECTED", Value::Null),
    ] {
        let app = bound_app()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let rid = private_due(&app, app.at, 2)?;
        bot.tick(app.at + 2.).await?;
        app.mock
            .paused
            .interrupt("before-message-post", bot.drain())
            .await?;
        bot.event(change, app.at + 3.).await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(app.mock.sent(CHANNEL).is_empty());
        assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn restored_home_or_permission_still_requires_a_fresh_member_check() -> Test {
    for change_home in [true, false] {
        let app = bound_app()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let rid = private_due(&app, app.at, 1)?;
        bot.tick(app.at + 2.).await?;
        app.mock
            .paused
            .interrupt("before-message-post", bot.drain())
            .await?;
        if change_home {
            switch_home(&app, &mut bot, 2).await?;
            switch_home(&app, &mut bot, 1).await?;
        } else {
            bot.engine
                .settings
                .set(Scope::Guild(1), "dm", &json!(false))?;
            bot.engine
                .settings
                .set(Scope::Guild(1), "dm", &json!(true))?;
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(app.mock.sent(CHANNEL).is_empty());
        assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
        app.mock.calls.borrow_mut().clear();
        bot.tick(app.at + 4.).await?;
        bot.drain().await?;
        assert_eq!(app.mock.calls.borrow()[0][1], "/guilds/1/members/11");
        assert_eq!(app.mock.sent(CHANNEL).len(), 1);
        assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_during_lookup_wins_over_private_reminder_delivery() -> Test {
    let app = bound_app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let rid = private_due(&app, app.at, 1)?;
    bot.tick(app.at + 2.).await?;
    app.mock
        .paused
        .interrupt("/guilds/1/members/11", bot.drain())
        .await?;
    assert!(
        bot.engine
            .reminders
            .cancel(rid, ReminderScope::Owner(11), app.at + 3.)?
            .is_some()
    );
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    assert!(app.mock.sent(CHANNEL).is_empty());
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "cancelled");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn switch_after_private_post_keeps_receipt_without_replay_or_stale_prompt() -> Test {
    let app = bound_app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let rid = private_due(&app, app.at, 1)?;
    bot.tick(app.at + 2.).await?;
    app.mock.paused.interrupt(CHANNEL, bot.drain()).await?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "sending");
    switch_home(&app, &mut bot, 2).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    assert_eq!(app.mock.sent(CHANNEL).len(), 1);
    next_dm_does_not_include_old_reminder(&app, &mut bot).await
}
