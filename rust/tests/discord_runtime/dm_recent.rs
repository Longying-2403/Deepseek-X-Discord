//! 近期私信摘录只进入本人点名的这一轮，不成为群聊历史或可翻阅的频道来源。
use super::*;
use dsbot::{
    settings::Scope,
    store::{CardStore, MemoryStore},
};

const NOTE: &str = "上周学会了吹陶笛";
const REPLY: &str = "练习曲是小星星";

fn setup() -> Result<App, Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    Ok(app)
}

async fn private(app: &App, bot: &mut Client<'_>, body: &str) -> Test {
    let mut msg = dm(601);
    msg["content"] = body.into();
    app.mock.answer.replace(Some(
        json!({"actions":[{"type":"reply","messages":[REPLY]}]}),
    ));
    bot.event(event("MESSAGE_CREATE", msg), app.at).await?;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    Ok(())
}

fn latest(app: &App) -> String {
    // 系统提示词自带“在私信里跟你聊过”的示例，只核对实际交给模型的对话。
    let prompts = app.mock.prompts.borrow();
    let messages = prompts.last().unwrap()["messages"].as_array().unwrap();
    serde_json::to_string(&messages[1..]).unwrap()
}

async fn with_memory<'a>(
    app: &'a App,
    svc: &'a Services<'a, Mock>,
    cards: &'a CardStore,
    mem: &'a MemoryStore,
) -> Result<Client<'a>, Box<dyn std::error::Error>> {
    let engine = Engine::new(&app.db, &app.cfg, Some(77))?
        .with_memory(cards, mem, app.at)?
        .with_roll(|| 1.);
    let mut bot = Bot::new(
        engine,
        &app.db,
        &app.cfg,
        svc,
        &app.http,
        app.mock.clone(),
        policy(),
    )?;
    let ready = json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"},{"id":"2"}]});
    bot.event(event("READY", ready), app.at).await?;
    for gid in [1, 2] {
        bot.event(event("GUILD_CREATE", guild(gid)), app.at).await?;
    }
    Ok(bot)
}

async fn ask(app: &App, bot: &mut Client<'_>, gid: u64) -> Test {
    let mut msg = message(620 + gid, "<@999> 问个问题");
    msg["guild_id"] = gid.to_string().into();
    msg["channel_id"] = (gid * 100).to_string().into();
    let previous = app.mock.prompts.borrow().len();
    bot.event(event("MESSAGE_CREATE", msg), now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), previous + 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn verify_dm_deleted_after_guild_removal() -> Test {
    let app = setup()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(event("MESSAGE_CREATE", dm(512)), app.at).await?;
    assert!(bot.engine.pending(900).is_empty());
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at + 1.)
        .await?;
    bot.event(
        event("MESSAGE_DELETE", json!({"channel_id":"900","id":"512"})),
        app.at + 1.5,
    )
    .await?;
    bot.tick(app.at + 5.).await?;
    bot.tick(app.at + 10.).await?;
    bot.drain().await?;
    let home = app.db.dm_home(11)?;
    let reused = app
        .mock
        .prompts
        .borrow()
        .iter()
        .any(|p| p.to_string().contains("私信问题"));
    assert!(
        !reused && home == Some((1, Some(900))),
        "撤回后仍进模型={reused}，归属={home:?}"
    );
    assert!(app.mock.prompts.borrow().is_empty());
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn waiting_dm_bulk_delete_after_ready_only_cancels_the_original_channel() -> Test {
    let app = setup()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    for mid in [601, 602, 603] {
        bot.event(event("MESSAGE_CREATE", dm(mid)), app.at).await?;
    }
    bot.event(event("DISCONNECTED", Value::Null), app.at + 0.5)
        .await?;
    let ready = json!({"user":{"id":"999","bot":true},"guilds":[{"id":"2"}]});
    bot.event(event("READY", ready), app.at + 1.).await?;
    bot.event(event("GUILD_CREATE", guild(2)), app.at + 1.)
        .await?;
    // 一条保留，两条撤回。其他私信或服务器频道给出的同一编号不能取消保留项。
    for bulk in [
        json!({"channel_id":"901","ids":["602"]}),
        json!({"guild_id":"2","channel_id":"200","ids":["602"]}),
        json!({"channel_id":"900","ids":["601","603"]}),
    ] {
        bot.event(event("MESSAGE_DELETE_BULK", bulk), app.at + 1.5)
            .await?;
    }
    bot.event(event("MESSAGE_CREATE", dm(601)), app.at + 1.6)
        .await?;
    bot.tick(app.at + 3.).await?;
    let kept = bot.engine.pending(900);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].message_id, 602);
    assert!(kept[0].moved_dm);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn verify_waiting_dm_does_not_enter_new_guild_excerpt() -> Test {
    let app = setup()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    let mut old = dm(601);
    old["content"] = NOTE.into();
    bot.event(event("MESSAGE_CREATE", old), app.at).await?;
    assert!(bot.engine.pending(900).is_empty());
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(404),
        code: Some(10007),
    });
    bot.tick(app.at + 3.).await?;
    bot.tick(app.at + 9.).await?;
    bot.drain().await?;
    let home = app.db.dm_home(11)?;
    assert_eq!(home, Some((2, Some(900))));
    assert!(latest(&app).contains(NOTE));
    ask(&app, &mut bot, 2).await?;
    assert!(
        !latest(&app).contains(NOTE),
        "原服排队私信进入了新服群聊模型请求，归属={home:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn withdrawing_a_memory_at_the_rest_queue_preserves_the_safe_part() -> Test {
    for personal in [true, false] {
        let app = setup()?;
        let svc = app.services();
        let cards = CardStore::in_memory()?;
        let mem = MemoryStore::in_memory()?;
        app.db.switch_dm(900, 11, 1)?;
        mem.dm_add(11, NOTE, false, "user", app.at)?;
        let mut bot = with_memory(&app, &svc, &cards, &mem).await?;
        app.mock.answer.replace(Some(
            json!({"actions":[{"type":"reply","messages":[NOTE,"下次见"]}]}),
        ));
        bot.event(
            event("MESSAGE_CREATE", message(700, "<@999> 还记得吗")),
            now(),
        )
        .await?;
        app.mock
            .paused
            .interrupt("before-guild-post", bot.drain())
            .await?;
        assert!(latest(&app).contains(NOTE));
        if personal {
            bot.engine.edit_dm_memory(11, 1, None, Some(true), now())?;
        } else {
            for enabled in [false, true] {
                bot.engine
                    .settings
                    .set(Scope::Guild(1), "dm_memory", &json!(enabled))?;
                bot.engine.refresh_privacy(now())?;
            }
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        let posts = app.mock.sent("/channels/100/messages");
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["content"], "下次见");
        assert!(
            app.db
                .record_turns(100)?
                .iter()
                .all(|t| !t.content.to_string().contains(NOTE))
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_private_reply_finishing_after_a_new_or_edited_secrecy_request_does_not_restore_old_text()
-> Test {
    for edit in [false, true] {
        let app = setup()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let mut old = dm(601);
        old["content"] = NOTE.into();
        bot.event(event("MESSAGE_CREATE", old), app.at).await?;
        bot.tick(app.at + 4.).await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        let mut later = dm(602);
        if !edit {
            later["content"] = "刚才的事请保密".into();
        }
        bot.event(event("MESSAGE_CREATE", later), now()).await?;
        if edit {
            let update = json!({"id":"602","channel_id":"900","edited_timestamp":"2026-10-07T00:00:00Z","content":"刚才的事请保密"});
            bot.event(event("MESSAGE_UPDATE", update), now()).await?;
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(
            app.db
                .record_turns(900)?
                .iter()
                .any(|t| t.content.to_string().contains(NOTE))
        );
        ask(&app, &mut bot, 1).await?;
        assert!(!latest(&app).contains(NOTE));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn private_input_awaiting_reply_during_a_move_is_never_an_excerpt_in_the_new_guild() -> Test {
    let app = setup()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let mut old = dm(601);
    old["content"] = NOTE.into();
    bot.event(event("MESSAGE_CREATE", old), app.at).await?;
    let mut change = command(602);
    change["data"] = json!({"name":"ds-dm","options":[{"type":1,"name":"服务器",
        "options":[{"type":3,"name":"服务器","value":"2"}]}]});
    bot.event(event("INTERACTION_CREATE", change), app.at + 1.)
        .await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    assert!(latest(&app).contains(NOTE));
    ask(&app, &mut bot, 2).await?;
    assert!(!latest(&app).contains(NOTE));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn background_sensitive_addition_revokes_earlier_excerpts_before_delivery() -> Test {
    use dsbot::{
        engine::compact::Mode,
        models::{ChannelInfo, Completion},
    };
    let app = setup()?;
    let svc = app.services();
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut bot = with_memory(&app, &svc, &cards, &mem).await?;
    private(&app, &mut bot, NOTE).await?;
    bot.event(
        event("MESSAGE_CREATE", message(602, "<@999> 最近如何")),
        now(),
    )
    .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    assert!(latest(&app).contains(NOTE));
    let info = ChannelInfo {
        dm_user: Some(11),
        ..Default::default()
    };
    let task = bot
        .engine
        .maintain(900, &info, Mode::Review, now() + 605.)?
        .unwrap();
    let done = Completion {
        content: json!({"dm_memory":{"add":"一项新的私人约定","sensitive":true}}).to_string(),
        ..Default::default()
    };
    drop(
        bot.engine
            .finish_maintenance(task, Ok(done), now() + 606.)?,
    );
    assert!(mem.dm_entries(11)?[0].sensitive);
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    // 旧结果不发，也不能不吭声：马上照撤回以后的内容重新问。
    assert!(!latest(&app).contains(NOTE));
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    ask(&app, &mut bot, 1).await?;
    assert!(!latest(&app).contains(NOTE));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn check_full_original_before_truncation_and_filter_against_updated_sensitive_memory() -> Test
{
    for suffix in [
        "别告诉别人",
        "別 告訴別人",
        "平常在海棠花园居住",
        "别在群里说",
        "不要在群里说",
        "別在群裡提",
        "不要在群里提",
    ] {
        let app = setup()?;
        let svc = app.services();
        let cards = CardStore::in_memory()?;
        let mem = MemoryStore::in_memory()?;
        let mut bot = with_memory(&app, &svc, &cards, &mem).await?;
        let body = format!("{NOTE}{}{suffix}", "这是普通内容".repeat(50));
        private(&app, &mut bot, &body).await?;
        if suffix.starts_with("平常") {
            mem.dm_add(11, suffix, true, "chat", now())?;
        }
        ask(&app, &mut bot, 1).await?;
        assert!(!latest(&app).contains(NOTE));
        assert!(!latest(&app).contains("在私信里跟你聊过"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn disabled_home_moved_deleted_or_expired_recents_never_reach_the_guild() -> Test {
    for case in [
        "dm",
        "dm_memory",
        "switch",
        "delete",
        "expiry",
        "zero",
        "restart",
        "linked",
    ] {
        let mut app = setup()?;
        if case == "zero" {
            app.cfg.engine.share_recent_hours = 0.;
        }
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        private(&app, &mut bot, NOTE).await?;
        match case {
            "dm" | "dm_memory" => {
                bot.engine
                    .settings
                    .set(Scope::Guild(1), case, &json!(false))?;
            }
            "switch" => bot.engine.move_dm(900, 11, 2)?,
            "delete" => {
                bot.event(
                    event("MESSAGE_DELETE", json!({"id":"601","channel_id":"900"})),
                    now(),
                )
                .await?
            }
            "expiry" => bot
                .engine
                .housekeep(now() + app.cfg.engine.share_recent_hours * 3600. + 1.)?,
            "restart" => {
                drop(bot);
                bot = app.online(&svc, policy()).await?;
            }
            "linked" => {
                bot.engine.link_channels(100, 200, now())?;
            }
            _ => {}
        }
        ask(&app, &mut bot, 1).await?;
        assert!(!latest(&app).contains(NOTE), "{case}");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cross_server_alone_never_allows_dm_recents_and_a_group_requires_both_guilds_enabled()
-> Test {
    for (linked, disabled, visible) in [
        (false, None, false),
        (true, None, true),
        (true, Some(1), false),
        (true, Some(2), false),
    ] {
        let app = setup()?;
        let svc = app.services();
        let cards = CardStore::in_memory()?;
        let mem = MemoryStore::in_memory()?;
        let mut bot = with_memory(&app, &svc, &cards, &mem).await?;
        bot.engine
            .settings
            .set(Scope::Global, "cross_server", &json!(true))?;
        bot.engine
            .settings
            .set(Scope::Global, "share_memory", &json!(true))?;
        if linked {
            bot.engine.link_guilds(1, 2, app.at)?;
        }
        private(&app, &mut bot, NOTE).await?;
        if let Some(gid) = disabled {
            bot.engine
                .settings
                .set(Scope::Guild(gid), "dm_memory", &json!(false))?;
        }
        ask(&app, &mut bot, 2).await?;
        assert_eq!(latest(&app).contains(NOTE), visible);
        assert!(!bot.engine.shared_sources(2, 200)?.contains(&900));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn new_confidentiality_request_or_deleted_source_replaces_an_in_flight_guild_reply() -> Test {
    for revoke in ["delete", "secret", "setting", "home"] {
        let app = setup()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        private(&app, &mut bot, NOTE).await?;
        bot.event(
            event("MESSAGE_CREATE", message(602, "<@999> 今天怎么样")),
            now(),
        )
        .await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        assert!(latest(&app).contains(NOTE));
        match revoke {
            "delete" => {
                bot.event(
                    event("MESSAGE_DELETE", json!({"id":"601","channel_id":"900"})),
                    now(),
                )
                .await?
            }
            "secret" => {
                let mut secret = dm(603);
                secret["content"] = "刚才的事请保密".into();
                bot.event(event("MESSAGE_CREATE", secret), now()).await?;
            }
            "setting" => {
                bot.engine
                    .settings
                    .set(Scope::Guild(1), "dm_memory", &json!(false))?;
            }
            _ => bot.engine.move_dm(900, 11, 2)?,
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(!latest(&app).contains(NOTE), "{revoke}");
        let sent = app.mock.sent("/channels/100/messages");
        assert_eq!(sent.len(), 1, "{revoke}：叫它的人要有回话");
        let turns = app.db.record_turns(100)?;
        assert_eq!(turns.len(), 2, "{revoke}");
        assert!(!turns[0].content.to_string().contains(NOTE), "{revoke}");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn only_the_caller_sees_their_own_recent_dm_once_even_without_guild_history_sharing() -> Test
{
    let app = setup()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    private(&app, &mut bot, NOTE).await?;
    let mut other = message(602, "<@999> 早上好");
    other["author"] = json!({"id":"12","username":"小雨"});
    bot.event(event("MESSAGE_CREATE", other.clone()), now())
        .await?;
    bot.drain().await?;
    assert!(!latest(&app).contains(NOTE));
    bot.event(
        event("MESSAGE_CREATE", message(603, "<@999> 我昨天学会了什么")),
        now(),
    )
    .await?;
    bot.drain().await?;
    let text = latest(&app);
    assert!(text.contains("在私信里跟你聊过") && text.contains(NOTE));
    assert!(!text.contains(REPLY));
    assert!(!bot.engine.shared_sources(1, 100)?.contains(&900));
    assert!(
        app.db
            .record_turns(100)?
            .iter()
            .all(|t| !t.content.to_string().contains(NOTE))
    );
    other["id"] = "604".into();
    bot.event(event("MESSAGE_CREATE", other), now()).await?;
    bot.drain().await?;
    assert!(!latest(&app).contains(NOTE));
    bot.event(
        event("MESSAGE_CREATE", message(605, "<@999> 再说一次")),
        now(),
    )
    .await?;
    bot.drain().await?;
    assert!(!latest(&app).contains(NOTE));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_request_without_a_mention_does_not_bring_private_words_along() -> Test {
    let app = setup()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.engine
        .settings
        .set(Scope::Guild(1), "proactive", &json!(true))?;
    private(&app, &mut bot, NOTE).await?;
    // 别人叫了它，它答了，接着留意这场聊天。
    let mut other = message(630, "<@999> 在吗");
    other["author"] = json!({"id":"12","username":"小红"});
    bot.event(event("MESSAGE_CREATE", other), now()).await?;
    bot.drain().await?;
    // 本人没 @ 它、接着让它设提醒。算叫了它，但私信里聊的不带。
    let mut plain = message(631, "十分钟后提醒我关火");
    plain["mentions"] = json!([]);
    let at = now() + 80.;
    bot.event(event("MESSAGE_CREATE", plain), at).await?;
    let remind = json!({"actions":[{"type":"remind","to":2,"in_minutes":10,"text":"关火"}]});
    app.mock.answers.borrow_mut().push_back(remind);
    bot.tick(at + 10.).await?;
    bot.drain().await?;
    let text = latest(&app);
    assert!(text.contains("在叫你，回应一下") && text.contains("提醒我关火"));
    assert!(!text.contains(NOTE), "{text}");
    // 真的叫了它才带上。
    ask(&app, &mut bot, 1).await?;
    assert!(latest(&app).contains(NOTE));
    Ok(())
}
