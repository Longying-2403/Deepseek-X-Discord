//! 一个请求慢了、被拒了，别的事照常进行，没办成的过会儿再办，不能悄悄丢掉。
use super::*;
use dsbot::store::{CardStore, MemoryStore};
use std::time::Instant;

const LOOKUP: &str = "/guilds/1/members/11";
const POSTS: &str = "/channels/100/messages";
/// 替身给 11 号新开的私信频道。
const FRESH_DM: &str = "/channels/901/messages";

fn bound(channel: i64) -> Result<App, Box<dyn std::error::Error>> {
    let app = App::new()?;
    app.db.switch_dm(channel, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    Ok(app)
}

/// 后台正查着他还在不在服务器，占着这条路由的队列。新来的私信也要查，不能互相等着谁都不动。
#[tokio::test(flavor = "current_thread")]
async fn a_new_private_message_is_accepted_while_another_lookup_is_running() -> Test {
    let app = bound(900)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(501)), app.at).await?;
    app.mock.one_by_one.set(true);
    bot.tick(app.at + 12.).await?;
    app.mock.paused.interrupt(LOOKUP, bot.drain()).await?;
    app.mock.paused.release.notify_one();
    let start = Instant::now();
    bot.event(event("MESSAGE_CREATE", dm(502)), now()).await?;
    assert!(start.elapsed() < Duration::from_secs(1), "干等了一阵");
    assert!(bot.engine.pending(900).iter().any(|m| m.message_id == 502));
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    Ok(())
}

/// Discord 一直不回应一个按钮，别的频道照常说话。那次回应转到后台办完。
#[tokio::test(flavor = "current_thread")]
async fn a_submission_that_takes_too_long_finishes_in_the_background() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let path = "/interactions/800/test-callback/callback";
    app.mock.paused.path.set(Some(path));
    let start = Instant::now();
    bot.event(event("INTERACTION_CREATE", command(800)), app.at)
        .await?;
    let waited = start.elapsed().as_secs_f64();
    assert!((2.5..4.5).contains(&waited), "等了 {waited} 秒");
    bot.event(event("MESSAGE_CREATE", message(801, "<@999> 在吗")), now())
        .await?;
    assert!(!app.mock.paused.replied.get());
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.paused.replied.get());
    assert_eq!(app.mock.sent(path).len(), 1);
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    Ok(())
}

/// 说好到点私信的，原来的频道删掉了也照样送到。
#[tokio::test(flavor = "current_thread")]
async fn a_reminder_by_private_message_does_not_need_its_old_channel() -> Test {
    for (refusals, status) in [(vec![], "done"), (vec![403], "failed")] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let id = app.db.add_reminder(&Reminder {
            dm: true,
            ..due(app.at)
        })?;
        let gone = json!({"guild_id":"1","id":"100"});
        bot.event(event("CHANNEL_DELETE", gone), now()).await?;
        app.mock.refuse("/channels/100", &[404]);
        app.mock.refuse(FRESH_DM, &refusals);
        for later in [0., 3., 6.] {
            bot.tick(now() + later).await?;
            bot.drain().await?;
        }
        assert_eq!(app.db.reminder(id)?.unwrap().status, status);
        assert_eq!(app.mock.sent(FRESH_DM).len(), 1);
        assert!(app.mock.sent(POSTS).is_empty());
    }
    Ok(())
}

/// 对方关了私信才改在频道里说。只是发得太快，就等一会儿再发，不能把私信的内容贴到频道里。
#[tokio::test(flavor = "current_thread")]
async fn a_rate_limit_never_turns_a_private_reminder_into_a_public_one() -> Test {
    for by_dm in [true, false] {
        for refused in [403, 429] {
            let app = App::new()?;
            let svc = app.services();
            let mut bot = app.online(&svc, policy()).await?;
            let id = app.db.add_reminder(&Reminder {
                dm: by_dm,
                ..due(app.at)
            })?;
            let (first, public) = if by_dm { (FRESH_DM, 0) } else { (POSTS, 1) };
            app.mock.refuse(first, &[refused]);
            bot.tick(now()).await?;
            bot.drain().await?;
            let status = app.db.reminder(id)?.unwrap().status;
            if refused == 429 {
                assert_eq!(status, "set");
                assert_eq!(app.mock.sent(POSTS).len(), public);
                bot.tick(now() + 3.).await?;
                bot.drain().await?;
                assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
                assert_eq!(app.mock.sent(first).len(), 2);
                assert_eq!(app.mock.sent(POSTS).len(), 2 * public);
            } else if by_dm {
                assert_eq!(status, "done");
                let said = app.mock.sent(POSTS);
                assert_eq!(said.len(), 1);
                assert_eq!(said[0]["allowed_mentions"]["users"], json!(["11"]));
            } else {
                assert_eq!(status, "failed");
            }
        }
    }
    Ok(())
}

/// 开私信频道时被限流，也只是晚一点。
#[tokio::test(flavor = "current_thread")]
async fn a_rate_limit_while_opening_the_private_channel_only_waits() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let id = app.db.add_reminder(&Reminder {
        dm: true,
        ..due(app.at)
    })?;
    app.mock.refuse("/users/@me/channels", &[429, 503]);
    for (later, status) in [(0., "set"), (3., "set"), (6., "done")] {
        bot.tick(now() + later).await?;
        bot.drain().await?;
        assert_eq!(app.db.reminder(id)?.unwrap().status, status);
    }
    assert!(app.mock.sent(POSTS).is_empty());
    Ok(())
}

/// 它暂时不在那个服务器里时撤回、改掉的私信，记录也要跟着改。
#[tokio::test(flavor = "current_thread")]
async fn a_private_message_withdrawn_while_the_bot_is_away_leaves_the_record() -> Test {
    for edited in [false, true] {
        withdrawn_while_away(edited).await?;
    }
    Ok(())
}
async fn withdrawn_while_away(edited: bool) -> Test {
    let app = bound(900)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(501)), app.at).await?;
    bot.tick(app.at + 12.).await?;
    bot.drain().await?;
    let kept = |app: &App| -> rusqlite::Result<bool> {
        let turns = app.db.record_turns(900)?;
        Ok(turns
            .iter()
            .any(|t| t.content.to_string().contains("私信问题")))
    };
    assert!(kept(&app)?);
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), now())
        .await?;
    if edited {
        let mut new = dm(501);
        new["content"] = "换个说法".into();
        new["edited_timestamp"] = "2026-10-07T00:00:00Z".into();
        bot.event(event("MESSAGE_UPDATE", new), now()).await?;
        let turns = app.db.record_turns(900)?;
        assert!(turns[0].content.to_string().contains("换个说法"));
    } else {
        let gone = json!({"channel_id":"900","id":"501"});
        bot.event(event("MESSAGE_DELETE", gone), now()).await?;
    }
    assert!(!kept(&app)?);
    Ok(())
}

/// 数据搬给另一个 Bot 用以后，和同一个人的私信频道号会变。
#[tokio::test(flavor = "current_thread")]
async fn the_same_person_in_a_new_private_channel_is_still_answered() -> Test {
    let app = bound(777)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(501)), app.at).await?;
    bot.tick(app.at + 12.).await?;
    bot.drain().await?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.mock.sent("/channels/900/messages").len(), 1);
    Ok(())
}

/// 一个频道的记录坏了，同一次检查里的其他频道照常回答，叫它的人看得到 ⚠️，也不会反复重来。
#[tokio::test(flavor = "current_thread")]
async fn one_broken_channel_does_not_silence_the_rest() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(601, "<@999> 早")), app.at)
        .await?;
    bot.drain().await?;
    (app.db.connection()).execute("UPDATE turns SET content='{' WHERE channel_id=100", [])?;
    let before = app.mock.prompts.borrow().len();
    bot.event(event("DISCONNECTED", Value::Null), now()).await?;
    let mut other = message(603, "<@999> 二问");
    other["guild_id"] = "2".into();
    other["channel_id"] = "200".into();
    for data in [message(602, "<@999> 一问"), other] {
        bot.event(event("MESSAGE_CREATE", data), now()).await?;
    }
    assert!(bot.event(event("RESUMED", json!({})), now()).await.is_err());
    bot.drain().await?;
    assert_eq!(app.mock.sent("/channels/200/messages").len(), 1);
    let warned = |mid: u64| {
        let prefix = format!("/channels/100/messages/{mid}/reactions/");
        let calls = app.mock.calls.borrow();
        (calls.iter())
            .filter(|c| c[1].as_str().unwrap_or_default().starts_with(&prefix))
            .count()
    };
    assert_eq!(warned(602), 1);
    for later in [3., 6., 9.] {
        bot.tick(now() + later).await?;
        bot.drain().await?;
    }
    assert_eq!(warned(602), 1);
    assert_eq!(app.mock.prompts.borrow().len(), before + 1);
    Ok(())
}

/// 那个服务器关掉了私信，自己的人设卡照样能改。
#[tokio::test(flavor = "current_thread")]
async fn a_card_can_be_edited_in_private_even_if_the_server_closed_private_chats() -> Test {
    let app = bound(900)?;
    let (cards, mem) = (CardStore::in_memory()?, MemoryStore::in_memory()?);
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.engine = Engine::new(&app.db, &app.cfg, Some(77))?
        .with_memory(&cards, &mem, app.at)?
        .with_tools(&svc);
    for gid in 1..=3 {
        bot.event(event("GUILD_CREATE", guild(gid)), app.at).await?;
    }
    (bot.engine.settings)
        .set(dsbot::settings::Scope::Guild(1), "dm", &json!("关"))
        .unwrap();
    let mut edit = command(820);
    edit["guild_id"] = Value::Null;
    edit["channel_id"] = "900".into();
    edit["user"] = edit["member"]["user"].take();
    edit["member"] = Value::Null;
    edit["data"] = json!({"name":"ds-rp"});
    bot.event(event("INTERACTION_CREATE", edit), now()).await?;
    let answer = &app.mock.sent("/interactions/820/test-callback/callback")[0];
    assert_eq!(answer["type"], 9, "{answer}");
    Ok(())
}

/// 只发私信的公告，预览里带上最后那句怎么退订。
#[tokio::test(flavor = "current_thread")]
async fn the_preview_of_a_private_announcement_shows_how_to_opt_out() -> Test {
    let app = bound(901)?;
    app.db.connection().execute(
        "INSERT INTO turns(channel_id,role,content,created_at) VALUES(901,'user','\"早\"',?)",
        [now()],
    )?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let mut ask = command(830);
    ask["member"] = json!({"user":{"id":"77","username":"主人"},"permissions":"8"});
    ask["data"] = json!({"name":"dsowner","options":[{"type":1,"name":"公告",
        "options":[{"name":"范围","type":3,"value":"dm"}]}]});
    let mut form = ask.clone();
    bot.event(event("INTERACTION_CREATE", ask), now()).await?;
    let opened = app.mock.sent("/interactions/830/test-callback/callback");
    form["id"] = "831".into();
    form["type"] = 5.into();
    form["data"] = json!({"custom_id":opened[0]["data"]["custom_id"],"components":[
        {"type":18,"component":{"type":4,"custom_id":"title","value":"新功能"}},
        {"type":18,"component":{"type":4,"custom_id":"body","value":"能点歌了"}}]});
    bot.event(event("INTERACTION_CREATE", form.clone()), now())
        .await?;
    let shown = app.mock.sent("/interactions/831/test-callback/callback");
    let text = shown[0]["data"]["embeds"][0]["description"].to_string();
    assert!(text.contains("能点歌了"), "{shown:?}");
    assert!(text.contains("/ds-dm 更新公告 值:关"), "{shown:?}");
    // 点了发送，Discord 没收下这次点击：先不发，按钮还能再点一次，不会发两遍。
    let button = &shown[0]["data"]["components"][0]["components"][0]["custom_id"];
    form["type"] = 3.into();
    form["data"] = json!({"component_type":2,"custom_id":button});
    form["id"] = "832".into();
    app.mock
        .refuse("/interactions/832/test-callback/callback", &[404]);
    bot.event(event("INTERACTION_CREATE", form.clone()), now())
        .await?;
    bot.drain().await?;
    assert!(app.mock.sent(FRESH_DM).is_empty());
    // 再点一次，这回 Discord 只是回话慢。
    form["id"] = "833".into();
    let path = "/interactions/833/test-callback/callback";
    app.mock.paused.path.set(Some(path));
    let start = Instant::now();
    bot.event(event("INTERACTION_CREATE", form), now()).await?;
    assert!(start.elapsed() < Duration::from_secs(1), "占住了事件循环");
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let news = app.mock.sent(FRESH_DM);
    assert_eq!(news.len(), 1, "{news:?}");
    assert!(news[0]["content"].to_string().contains("能点歌了"));
    Ok(())
}

/// 回答写好、正要发的时候，读过的那个频道关掉了共享：话不发，加个 ⚠️，之后照常回答，不能卡住。
#[tokio::test(flavor = "current_thread")]
async fn a_source_closed_while_sending_ends_with_a_warning_and_never_hangs() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let rules = Restrictions {
        channels: vec![100, 101],
        ..policy()
    };
    let mut bot = app.online(&svc, rules).await?;
    let share = |bot: &mut Client<'_>, on: bool| {
        (bot.engine.settings)
            .set(dsbot::settings::Scope::Guild(1), "share_memory", &json!(on))
            .unwrap();
        bot.engine.refresh_privacy(now())
    };
    share(&mut bot, true)?;
    let mut there = message(601, "<@999> 暗号是紫荆花园");
    there["channel_id"] = "101".into();
    bot.event(event("MESSAGE_CREATE", there), now()).await?;
    bot.drain().await?;
    *app.mock.answer.borrow_mut() =
        Some(json!({"actions":[{"type":"recall","channel":"不在白名单"}]}));
    let call = message(602, "<@999> 那边说了什么");
    bot.event(event("MESSAGE_CREATE", call), now()).await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    let asked = app.mock.prompts.borrow().last().unwrap().to_string();
    assert!(asked.contains("紫荆花园"));
    share(&mut bot, false)?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    let warned = app.mock.calls.borrow().iter().any(|c| {
        let path = c[1].as_str().unwrap_or_default();
        path.starts_with("/channels/100/messages/602/reactions/")
    });
    assert!(warned);
    let next = message(603, "<@999> 再问一句");
    bot.event(event("MESSAGE_CREATE", next), now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    Ok(())
}

/// 说好发私信的提醒，它后来退出了那个服务器也照样送到。
#[tokio::test(flavor = "current_thread")]
async fn a_reminder_by_private_message_survives_leaving_the_server() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let everywhere = Restrictions {
        channels: vec![],
        ..policy()
    };
    let mut bot = app.online(&svc, everywhere).await?.with_joined_guilds();
    let id = app.db.add_reminder(&Reminder {
        dm: true,
        ..due(app.at)
    })?;
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), now())
        .await?;
    app.mock.refuse("/channels/100", &[404]);
    for later in [0., 3.] {
        bot.tick(now() + later).await?;
        bot.drain().await?;
    }
    assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
    assert_eq!(app.mock.sent(FRESH_DM).len(), 1);
    Ok(())
}

/// 私信频道号变了以后，直接在新的私信里换服务器也行，不用先说句话。
#[tokio::test(flavor = "current_thread")]
async fn the_server_can_be_chosen_from_a_new_private_channel() -> Test {
    let app = bound(777)?;
    app.db.connection().execute(
        "INSERT INTO turns(channel_id,role,content,created_at) VALUES(777,'user','\"旧私信\"',?)",
        [now()],
    )?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let mut cmd = command(841);
    cmd["guild_id"] = Value::Null;
    cmd["channel_id"] = "900".into();
    cmd["user"] = cmd["member"]["user"].take();
    cmd["member"] = Value::Null;
    cmd["data"]["options"] = json!([{"name":"服务器","type":1,"options":[
        {"name":"服务器","type":3,"value":"2"}
    ]}]);
    bot.event(event("INTERACTION_CREATE", cmd), now()).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    // 回话里说清空了，旧频道的记录就要真的清掉。
    assert!(app.db.record_turns(777)?.is_empty());
    Ok(())
}

/// 数据库坏了要退出，让外面重启。中间一直有人打字、说话，也不能把次数清零。
#[tokio::test(flavor = "current_thread")]
async fn a_broken_database_ends_in_a_restart_even_on_a_busy_bot() -> Test {
    let mut app = App::new()?;
    app.cfg.bot.tick_seconds = 0.5;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    app.db.connection().execute_batch("DROP TABLE reminders")?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let chatter = async {
        loop {
            let typing = json!({"channel_id":"100","guild_id":"1","user_id":"12"});
            if tx.send(event("TYPING_START", typing)).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        done = timeout(Duration::from_secs(20), bot.run_events(&mut rx)) => assert!(done?.is_err()),
        () = chatter => unreachable!(),
    }
    Ok(())
}

/// 说的话没能记下来，叫它的人看得到 ⚠️。
#[tokio::test(flavor = "current_thread")]
async fn a_question_that_cannot_be_stored_is_flagged() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    app.db.connection().execute_batch("DROP TABLE msgmap")?;
    let call = message(851, "<@999> 在吗");
    let _ = bot.event(event("MESSAGE_CREATE", call), now()).await;
    let _ = bot.drain().await;
    let calls = app.mock.calls.borrow();
    let warned = (calls.iter())
        .filter_map(|c| c[1].as_str())
        .any(|path| path.starts_with("/channels/100/messages/851/reactions/"));
    assert!(warned, "{calls:?}");
    Ok(())
}
