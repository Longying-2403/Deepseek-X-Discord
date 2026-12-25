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
async fn deleting_a_guild_excerpt_does_not_skip_dm_membership_recheck() -> Test {
    let app = App::new()?;
    let svc = app.services();
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", message(512, "<@999> 临时的群聊原话")),
        app.at,
    )
    .await?;
    bot.drain().await?;
    bot.event(event("MESSAGE_CREATE", dm(513)), now()).await?;
    bot.tick(now() + 9.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    assert!(
        app.mock
            .prompts
            .borrow()
            .last()
            .unwrap()
            .to_string()
            .contains("临时的群聊原话")
    );
    let gone = json!({"id":"512", "guild_id":"1", "channel_id":"100"});
    bot.event(event("MESSAGE_DELETE", gone), now()).await?;
    *app.mock.primary.borrow_mut() = Some(departed());
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(outcomes(&app.db)?, ["reply", "discarded"]);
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

#[tokio::test(flavor = "current_thread")]
async fn audit_pending_switch() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 2, "新服务器标志")?;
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
    let c = json!({"name":"ds-dm","options":[{"type":1,"name":"服务器","options":[{"type":3,"name":"服务器","value":"2"}]}]});
    bot.event(personal(704, 2, c), app.at + 2.).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    bot.tick(app.at + 30.).await?;
    bot.tick(app.at + 45.).await?;
    bot.drain().await?;
    let ps = app.mock.prompts.borrow();
    assert!(
        !ps.iter()
            .any(|p| p.to_string().contains("新服务器标志") && p.to_string().contains("私信问题")),
        "换服前的私信进入了新服务器的请求"
    );
    assert!(bot.engine.pending(900).is_empty() && ps.is_empty());
    assert!(app.db.record_turns(900)?.is_empty() && outcomes(&app.db)?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn audit_pending_clear() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "旧服备注", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 1.)
        .await?;
    assert!(bot.engine.pending(900).is_empty());
    *app.mock.primary.borrow_mut() = None;
    let c = json!({"name":"ds-dm","options":[{"type":1,"name":"清空"}]});
    bot.event(personal(705, 2, c), app.at + 2.).await?;
    assert!(
        app.mock
            .sent("/interactions/705/test-callback/callback")
            .iter()
            .any(|c| c.to_string().contains("已清空私信聊天记录")),
        "没有收到清空回执"
    );
    // 重连时网关补发同一条消息，也不能当成清空后新发来的问题。
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 3.)
        .await?;
    bot.tick(app.at + 30.).await?;
    bot.tick(app.at + 45.).await?;
    bot.drain().await?;
    assert!(
        !app.mock
            .prompts
            .borrow()
            .iter()
            .any(|p| p.to_string().contains("私信问题")),
        "清空后旧私信仍进入请求"
    );
    assert!(app.db.record_turns(900)?.is_empty() && outcomes(&app.db)?.is_empty());
    Ok(())
}

/// 等确认的时候查出他已经不在原来的服务器：这几条照样要回，换到他还在的服务器，或者他又回来了就照旧。
#[tokio::test(flavor = "current_thread")]
async fn a_waiting_batch_is_still_answered_after_leaving_the_server() -> Test {
    for (cause, home) in [("retry", 2), ("command", 1), ("member", 1), ("guild", 1)] {
        let app = App::new()?;
        app.db.switch_dm(900, 11, 1)?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        *app.mock.primary.borrow_mut() = Some(DiscordError {
            status: Some(503),
            code: None,
        });
        for mid in [512, 513] {
            bot.event(event("MESSAGE_CREATE", dm(mid)), app.at).await?;
        }
        *app.mock.primary.borrow_mut() = Some(departed());
        match cause {
            "retry" => bot.tick(app.at + 3.).await?,
            "command" => {
                let status = json!({"name":"ds-dm","options":[{"type":1,"name":"状态"}]});
                bot.event(personal(707, 2, status), app.at + 1.).await?;
            }
            "member" => {
                let removed = json!({"guild_id":"1","user":{"id":"11"}});
                bot.event(event("GUILD_MEMBER_REMOVE", removed), app.at + 1.)
                    .await?;
            }
            _ => {
                bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at + 1.)
                    .await?;
                bot.event(event("GUILD_CREATE", guild(1)), app.at + 2.)
                    .await?;
            }
        }
        *app.mock.primary.borrow_mut() = None;
        bot.tick(app.at + 5.).await?;
        assert_eq!(app.db.dm_home(11)?, Some((home, Some(900))), "{cause}");
        let kept: Vec<_> = bot
            .engine
            .pending(900)
            .iter()
            .map(|m| (m.message_id, m.guild_id))
            .collect();
        let gid = home as u64;
        assert_eq!(kept, [(512, gid), (513, gid)], "{cause}");
        assert!(
            bot.engine
                .pending(900)
                .iter()
                .all(|m| m.moved_dm == (gid != 1)),
            "整批排队私信都要保留换服状态：{cause}"
        );
        bot.tick(app.at + 10.).await?;
        bot.drain().await?;
        assert_eq!(app.mock.prompts.borrow().len(), 1, "{cause}");
        let replies = app.mock.sent("/channels/900/messages");
        assert_eq!(replies.last().unwrap()["content"], "收到啦", "{cause}");
    }
    Ok(())
}

/// 原来的服务器他已经不在了，换哪个又一时查不到：过几秒再查，不能不吭声。
#[tokio::test(flavor = "current_thread")]
async fn a_dm_waits_until_the_next_server_is_confirmed() -> Test {
    for failures in [1, 2] {
        let app = App::new()?;
        app.db.switch_dm(900, 11, 1)?;
        app.db.set_dm_prompt(11, 2, "新归属提示")?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        *app.mock.primary.borrow_mut() = Some(departed());
        app.mock.failing.set(failures);
        bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
        assert!(bot.engine.pending(900).is_empty());
        assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
        for wait in [3., 9.] {
            bot.tick(app.at + wait).await?;
        }
        bot.tick(app.at + 15.).await?;
        bot.drain().await?;
        assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
        let prompts = app.mock.prompts.borrow();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].to_string().contains("新归属提示"));
        let said = app.mock.sent("/channels/900/messages");
        assert_eq!(said.len(), 2);
        assert!(said[0].to_string().contains("原服务器不再可用"));
        assert_eq!(said[1]["content"], "收到啦");
    }
    Ok(())
}

/// 一直查不到：放弃的时候说一声，几条一起只说一次。
#[tokio::test(flavor = "current_thread")]
async fn giving_up_on_a_waiting_dm_tells_the_user_once() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
    bot.event(event("MESSAGE_CREATE", dm(513)), app.at + 1.)
        .await?;
    for wait in [3., 9., 25.] {
        bot.tick(app.at + wait).await?;
        assert!(app.mock.sent("/channels/900/messages").is_empty());
    }
    for wait in [90., 95., 200.] {
        bot.tick(app.at + wait).await?;
        let said = app.mock.sent("/channels/900/messages");
        assert_eq!(said.len(), 1, "{wait}");
        assert_eq!(
            said[0]["content"],
            "Discord 暂时查不到你在哪个服务器里，刚才的私信没能处理。请过一会儿再发一次。"
        );
    }
    assert!(app.mock.prompts.borrow().is_empty());
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    // 恢复以后重新发的照常处理。
    *app.mock.primary.borrow_mut() = None;
    bot.event(event("MESSAGE_CREATE", dm(514)), app.at + 201.)
        .await?;
    assert_eq!(bot.engine.pending(900).len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn checking_status_and_reselecting_the_same_home_preserve_waiting_edits() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
    *app.mock.primary.borrow_mut() = None;
    let status = json!({"name":"ds-dm","options":[{"type":1,"name":"状态"}]});
    bot.event(personal(705, 2, status), app.at + 1.).await?;
    let same = json!({"name":"ds-dm","options":[{"type":1,"name":"服务器",
        "options":[{"type":3,"name":"服务器","value":"1"}]}]});
    bot.event(personal(706, 2, same), app.at + 1.).await?;
    let edit = json!({"id":"512","channel_id":"900","content":"改后的问题"});
    bot.event(event("MESSAGE_UPDATE", edit), app.at + 1.)
        .await?;
    bot.tick(app.at + 5.).await?;
    bot.tick(app.at + 10.).await?;
    bot.drain().await?;
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 1);
    let text = prompts[0].to_string();
    assert!(text.contains("改后的问题") && !text.contains("私信问题"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unbound_first_batch_recovers_together_unless_explicitly_cleared() -> Test {
    for clear in [true, false] {
        let app = App::new()?;
        let svc = app.services();
        let mut r = policy();
        r.guilds = vec![1];
        let mut bot = app.online(&svc, r).await?;
        *app.mock.primary.borrow_mut() = Some(DiscordError {
            status: Some(503),
            code: None,
        });
        for mid in [512, 513] {
            bot.event(event("MESSAGE_CREATE", dm(mid)), app.at).await?;
        }
        assert!(app.db.dm_home(11)?.is_none());
        if clear {
            let mut c = command(706);
            c["data"] = json!({"name":"ds-dm","options":[{"type":1,"name":"清空"}]});
            bot.event(event("INTERACTION_CREATE", c), app.at + 1.)
                .await?;
        }
        *app.mock.primary.borrow_mut() = None;
        bot.tick(app.at + 5.).await?;
        assert_eq!(bot.engine.pending(900).len(), if clear { 0 } else { 2 });
        assert!(bot.engine.pending(900).iter().all(|m| !m.moved_dm));
        assert_eq!(app.db.dm_home(11)?, (!clear).then_some((1, Some(900))));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unbound_owner_dm_accepts_an_edit_without_an_author_only_in_the_same_channel() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let r = Restrictions {
        guilds: vec![1],
        owner: 11,
        direct_messages: false,
        ..policy()
    };
    let mut bot = app.online(&svc, r).await?.with_owner_dm();
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
    assert!(app.db.dm_home(11)?.is_none());
    for edit in [
        json!({"id":"512","channel_id":"900","content":"主人改过的问题"}),
        json!({"id":"512","channel_id":"901","content":"其他频道的编辑"}),
        json!({"id":"512","channel_id":"900","author":{"id":"12"},"content":"他人的编辑"}),
    ] {
        bot.event(event("MESSAGE_UPDATE", edit), app.at + 1.)
            .await?;
    }
    *app.mock.primary.borrow_mut() = None;
    bot.tick(app.at + 5.).await?;
    let batch = bot.engine.pending(900);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].text, "主人改过的问题");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn waiting_dm_ignores_replay_even_after_global_dedup_eviction() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
    let edit = json!({"id":"512","channel_id":"900","content":"只处理改后的问题"});
    bot.event(event("MESSAGE_UPDATE", edit), app.at + 1.)
        .await?;
    // 其他频道的消息把这条私信挤出了最近 4096 个编号。
    for start in (10_000..14_100).step_by(100) {
        let ids: Vec<_> = (start..start + 100).map(|n| n.to_string()).collect();
        let bulk = json!({"guild_id":"1","channel_id":"100","ids":ids});
        bot.event(event("MESSAGE_DELETE_BULK", bulk), app.at + 1.)
            .await?;
    }
    *app.mock.primary.borrow_mut() = None;
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at + 1.)
        .await?;
    assert!(bot.engine.pending(900).is_empty());
    bot.tick(app.at + 5.).await?;
    let batch = bot.engine.pending(900);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].text, "只处理改后的问题");
    Ok(())
}
