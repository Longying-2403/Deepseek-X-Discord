//! 恢复主动会话时没有任何新消息。交换首次清理和服务器快照的顺序。
use super::*;
use dsbot::{settings::Scope, store::preferences::Reach};

const THREE_HOURS: f64 = 3. * 3600.;
const MEMBER: &str = "/guilds/1/members/11";

fn app() -> Result<App, Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.engine.bubble_from_hour = 0;
    app.cfg.engine.bubble_until_hour = 0;
    app.cfg.engine.max_searches_per_round = 0;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    Ok(app)
}

fn enable_reach(app: &App) -> Test {
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_reach(
        11,
        Some(&Reach {
            level: "high".into(),
            from_hour: None,
            until_hour: None,
        }),
    )?;
    Ok(())
}

async fn restore<'a>(
    app: &'a App,
    svc: &'a Services<'a, Mock>,
    tick_first: bool,
) -> Result<Client<'a>, Box<dyn std::error::Error>> {
    let engine = Engine::new(&app.db, &app.cfg, Some(77))?.with_roll(|| 1.);
    let mut bot = Bot::new(
        engine,
        &app.db,
        &app.cfg,
        svc,
        &app.http,
        app.mock.clone(),
        policy(),
    )?;
    let ready = json!({"user":{"id":"999","username":"小D","bot":true},"guilds":[{"id":"1"}]});
    bot.event(event("READY", ready), app.at).await?;
    if tick_first {
        bot.tick(app.at).await?;
    }
    bot.event(event("GUILD_CREATE", guild(1)), app.at + 1.)
        .await?;
    bot.tick(app.at + 2.).await?;
    Ok(bot)
}

#[tokio::test(flavor = "current_thread")]
async fn restored_bubble_needs_neither_a_new_message_nor_a_second_snapshot() -> Test {
    for tick_first in [true, false] {
        let app = app()?;
        let mut setup = Engine::new(&app.db, &app.cfg, Some(77))?;
        setup
            .settings
            .set(Scope::Channel(100), "bubble", &json!("high"))?;
        drop(setup);
        let svc = app.services();
        let mut bot = restore(&app, &svc, tick_first).await?;
        bot.tick(app.at + THREE_HOURS).await?;
        bot.drain().await?;
        assert!(app.mock.prompts.borrow().is_empty());
        bot.tick(app.at + THREE_HOURS + 3.).await?;
        bot.drain().await?;
        assert_eq!(
            app.mock.prompts.borrow().len(),
            1,
            "tick_first={tick_first}"
        );
        assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
        assert_eq!(app.db.bubble_state(100)?.1, 1);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn restored_private_reach_survives_cleanup_during_membership_check() -> Test {
    for tick_first in [true, false] {
        let app = app()?;
        enable_reach(&app)?;
        let svc = app.services();
        let mut bot = restore(&app, &svc, tick_first).await?;
        app.mock.paused.interrupt(MEMBER, bot.drain()).await?;
        for offset in [65., 130.] {
            bot.tick(app.at + offset).await?;
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert_eq!(app.mock.calls.borrow().len(), 1);
        bot.tick(app.at + 131.).await?;
        bot.tick(app.at + THREE_HOURS + 130.).await?;
        bot.drain().await?;
        assert!(app.mock.prompts.borrow().is_empty());
        bot.tick(app.at + THREE_HOURS + 132.).await?;
        bot.drain().await?;
        assert_eq!(
            app.mock.prompts.borrow().len(),
            1,
            "tick_first={tick_first}"
        );
        assert_eq!(app.mock.sent("/channels/900/messages").len(), 1);
        assert_eq!(app.db.bubble_state(900)?.1, 1);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn transient_member_failure_retries_without_polling_every_tick() -> Test {
    let app = app()?;
    enable_reach(&app)?;
    let svc = app.services();
    let mut bot = restore(&app, &svc, false).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.drain().await?;
    for offset in [3., 5., 10., 20., 40.] {
        bot.tick(app.at + offset).await?;
        bot.drain().await?;
    }
    assert_eq!(app.mock.calls.borrow().len(), 1);
    *app.mock.primary.borrow_mut() = None;
    for offset in [65., 66., THREE_HOURS + 67., THREE_HOURS + 68.] {
        bot.tick(app.at + offset).await?;
        bot.drain().await?;
    }
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert_eq!(app.mock.sent("/channels/900/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn disabled_contact_and_unconfirmed_membership_never_send() -> Test {
    for disabled in [true, false] {
        let app = app()?;
        enable_reach(&app)?;
        let svc = app.services();
        let mut bot = restore(&app, &svc, true).await?;
        if disabled {
            app.db.set_dm_reach(11, None)?;
        } else {
            *app.mock.primary.borrow_mut() = Some(DiscordError {
                status: Some(404),
                code: Some(10007),
            });
        }
        bot.drain().await?;
        for offset in [65., THREE_HOURS + 70., THREE_HOURS + 72.] {
            bot.tick(app.at + offset).await?;
            bot.drain().await?;
        }
        assert!(app.mock.prompts.borrow().is_empty());
        assert_eq!(app.mock.calls.borrow().len(), 1);
    }
    Ok(())
}
