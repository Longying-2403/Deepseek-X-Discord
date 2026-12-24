use super::*;

fn departed() -> DiscordError {
    DiscordError {
        status: Some(404),
        code: Some(10007),
    }
}

async fn spoke(bot: &mut Client<'_>, at: f64) -> Test {
    let mut ordinary = message(452, "普通发言");
    ordinary["mentions"] = json!([]);
    bot.event(event("MESSAGE_CREATE", ordinary), at).await?;
    Ok(())
}

fn personal(id: u64, kind: u64, data: Value) -> Event {
    event(
        "INTERACTION_CREATE",
        json!({
            "id":id,"type":kind,"channel_id":"900","channel":{"id":"900","type":1},
            "application_id":"999","token":"test-callback","user":{"id":"11"},"data":data
        }),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn guild_message_cannot_authorize_old_home_after_departure() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "旧归属提示")?;
    app.db.set_dm_prompt(11, 2, "新归属提示")?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    spoke(&mut bot, app.at).await?;
    *app.mock.primary.borrow_mut() = Some(departed());
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 1.)
        .await?;
    bot.tick(app.at + 9.).await?;
    bot.drain().await?;
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 1);
    let payload = prompts[0].to_string();
    assert!(!payload.contains("旧归属提示"));
    assert!(payload.contains("新归属提示"));
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert_eq!(app.db.record_guild(900)?, Some(2));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn no_replacement_or_uncertain_membership_preserves_home_and_history() -> Test {
    for err in [
        departed(),
        DiscordError {
            status: Some(503),
            code: None,
        },
    ] {
        let app = App::new()?;
        app.db.switch_dm(900, 11, 1)?;
        app.db.add_channel_note(900, "只在原服可见", app.at)?;
        let svc = app.services();
        let mut r = policy();
        if err.status == Some(404) {
            r.guilds = vec![1];
        }
        let mut bot = app.online(&svc, r).await?;
        spoke(&mut bot, app.at).await?;
        *app.mock.primary.borrow_mut() = Some(err);
        bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 1.)
            .await?;
        assert!(bot.engine.pending(900).is_empty());
        bot.tick(app.at + 9.).await?;
        bot.drain().await?;
        assert!(app.mock.prompts.borrow().is_empty());
        assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
        assert_eq!(app.db.channel_notes(900)?[0].1, "只在原服可见");
        assert!(
            app.mock
                .calls
                .borrow()
                .iter()
                .all(|c| c[1] != "/guilds/2/members/11")
        );
        *app.mock.primary.borrow_mut() = None;
        bot.event(event("MESSAGE_CREATE", dm(513)), app.at + 10.)
            .await?;
        // 当时问不到的那条没有丢，确认以后按先后一起处理。
        bot.tick(app.at + 40.).await?;
        let kept = if err.status == Some(503) { 2 } else { 1 };
        assert_eq!(bot.engine.pending(900).len(), kept);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn temporarily_unavailable_guild_never_falls_back_to_a_different_home() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "保留记录", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        app.at,
    )
    .await?;
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 1.)
        .await?;
    assert!(bot.engine.pending(900).is_empty());
    assert!(app.mock.calls.borrow().is_empty());
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.db.channel_notes(900)?[0].1, "保留记录");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_form_and_submission_cannot_reuse_departed_membership() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "原提示词")?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let prompt = json!({"name":"ds-dm","options":[{"type":1,"name":"个人提示词"}]});
    bot.event(personal(701, 2, prompt.clone()), app.at).await?;
    let out = app.mock.sent("/interactions/701/test-callback/callback");
    assert_eq!(out[0]["type"], 9);
    let submit = json!({"custom_id":out[0]["data"]["custom_id"],
        "components":[{"type":18,"component":{"type":4,"custom_id":"text","value":"不应写入"}}]});
    *app.mock.primary.borrow_mut() = Some(departed());
    bot.event(personal(702, 5, submit), app.at + 1.).await?;
    bot.event(personal(703, 2, prompt), app.at + 2.).await?;
    assert_eq!(app.db.dm_prompt(11, 1)?, "原提示词");
    let denied = app.mock.sent("/interactions/703/test-callback/callback");
    assert_eq!(denied[0]["type"], 4);
    assert!(!denied[0].to_string().contains("原提示词"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn manual_switch_requires_fresh_membership_of_requested_server() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 2)?;
    app.db.add_channel_note(900, "仍在二服", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    spoke(&mut bot, app.at).await?;
    *app.mock.primary.borrow_mut() = Some(departed());
    let switch = json!({"name":"ds-dm","options":[{"type":1,"name":"服务器",
        "options":[{"type":3,"name":"服务器","value":"1"}]}]});
    bot.event(personal(704, 2, switch), app.at + 1.).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert_eq!(app.db.channel_notes(900)?[0].1, "仍在二服");
    assert!(
        app.mock
            .calls
            .borrow()
            .iter()
            .any(|c| c[1] == "/guilds/1/members/11")
    );
    Ok(())
}

async fn queued_dm<'a>(
    app: &'a App,
    svc: &'a Services<'a, Mock>,
) -> Result<Client<'a>, Box<dyn std::error::Error>> {
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let mut bot = app.online(svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(513)), app.at).await?;
    bot.tick(app.at + 9.).await?;
    Ok(bot)
}

fn outcomes(db: &Store) -> rusqlite::Result<Vec<String>> {
    db.connection()
        .prepare("SELECT outcome FROM usage")?
        .query_map([], |r| r.get(0))?
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn deletion_during_first_membership_check_blocks_model_and_usage() -> Test {
    for delete in [true, false] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = queued_dm(&app, &svc).await?;
        app.mock
            .paused
            .interrupt("/guilds/1/members/11", bot.drain())
            .await?;
        if delete {
            bot.event(
                event("MESSAGE_DELETE", json!({"id":"513","channel_id":"900"})),
                now(),
            )
            .await?;
        } else {
            for enabled in [false, true] {
                bot.engine
                    .settings
                    .set(dsbot::settings::Scope::Guild(1), "dm", &json!(enabled))?;
            }
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        // 删了就不答。只是设置关了又开，照现在的设置重新开始，不能丢掉。
        let expected = usize::from(!delete);
        assert_eq!(app.mock.prompts.borrow().len(), expected);
        assert_eq!(outcomes(&app.db)?.len(), expected);
        assert_eq!(app.db.record_turns(900)?.len(), expected * 2);
        assert_eq!(app.mock.sent("/channels/900/messages").len(), expected);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn temporary_failure_after_generation_still_delivers_the_reply() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = queued_dm(&app, &svc).await?;
    bot.drain().await?;
    let history = app.db.record_turns(900)?;
    assert_eq!(history.len(), 2);
    bot.event(event("MESSAGE_CREATE", dm(514)), now()).await?;
    bot.tick(now() + 9.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    // 刚确认过他还在，一次查询失败不能让回复消失。
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.db.record_turns(900)?.len(), 4);
    assert_eq!(app.mock.sent("/channels/900/messages").len(), 2);
    assert_eq!(outcomes(&app.db)?, ["reply", "reply"]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn departure_after_binding_before_model_dispatch_never_spends_or_persists() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = queued_dm(&app, &svc).await?;
    *app.mock.primary.borrow_mut() = Some(departed());
    bot.drain().await?;
    assert!(app.mock.prompts.borrow().is_empty());
    assert!(outcomes(&app.db)?.is_empty());
    assert!(app.db.record_turns(900)?.is_empty());
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn departure_during_model_request_settles_once_without_committing_history() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = queued_dm(&app, &svc).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    *app.mock.primary.borrow_mut() = Some(departed());
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert_eq!(outcomes(&app.db)?, ["discarded"]);
    assert!(app.db.record_turns(900)?.is_empty());
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn departure_detected_by_command_or_gateway_invalidates_inflight_dm_even_after_rejoin() -> Test
{
    for command in [true, false] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = queued_dm(&app, &svc).await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        if command {
            *app.mock.primary.borrow_mut() = Some(departed());
            let status = json!({"name":"ds-dm","options":[{"type":1,"name":"状态"}]});
            bot.event(personal(705, 2, status), app.at + 10.).await?;
        } else {
            bot.event(
                event(
                    "GUILD_MEMBER_REMOVE",
                    json!({"guild_id":"1","user":{"id":"11"}}),
                ),
                app.at + 10.,
            )
            .await?;
        }
        *app.mock.primary.borrow_mut() = None;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert_eq!(outcomes(&app.db)?, ["discarded"]);
        assert!(app.db.record_turns(900)?.is_empty());
        assert!(app.mock.sent("/channels/900/messages").is_empty());
    }
    Ok(())
}
