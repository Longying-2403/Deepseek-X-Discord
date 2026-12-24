//! Gateway 掉线时与模型、REST 回执交错。所有请求在进程内完成。
use super::*;
use dsbot::settings::Scope;

const POSTS: &str = "/channels/100/messages";

fn app() -> Result<App, Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    Ok(app)
}

async fn finish_model_offline(app: &App, bot: &mut Client<'_>) -> Test {
    bot.event(event("MESSAGE_CREATE", message(557, "<@999> 你好")), app.at)
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at + 1.)
        .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    Ok(())
}

async fn resume<'a, A: Api + 'a>(bot: &mut Bot<'a, A, Mock>, at: f64) -> Test {
    bot.event(event("RESUMED", json!({})), at).await?;
    bot.tick(at + 1.).await?;
    bot.drain().await?;
    Ok(())
}

fn one_model_call(app: &App) -> Test {
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    let rows: i64 = app
        .db
        .connection()
        .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0))?;
    assert_eq!(rows, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn generated_offline_is_delivered_once_with_one_history_and_usage_record() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    finish_model_offline(&app, &mut bot).await?;
    resume(&mut bot, now()).await?;
    resume(&mut bot, now() + 2.).await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["content"], "收到啦");
    assert_eq!(sent[0]["message_reference"]["message_id"], "557");
    assert_eq!(app.db.record_turns(100)?.len(), 2);
    one_model_call(&app)
}

#[tokio::test(flavor = "current_thread")]
async fn first_segment_acknowledged_offline_only_resumes_unsent_tail() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.answer.borrow_mut() =
        Some(json!({"actions":[{"type":"reply","messages":["第一段","第二段"]}]}));
    bot.event(
        event("MESSAGE_CREATE", message(558, "<@999> 分两段")),
        app.at,
    )
    .await?;
    app.mock.paused.interrupt(POSTS, bot.drain()).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at + 1.)
        .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    resume(&mut bot, now()).await?;
    resume(&mut bot, now() + 2.).await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["content"], "第一段");
    assert_eq!(sent[1]["content"], "第二段");
    assert!(sent[1].get("message_reference").is_none());
    assert_eq!(app.db.record_turns(100)?.len(), 2);
    one_model_call(&app)
}

#[tokio::test(flavor = "current_thread")]
async fn deleted_or_disabled_while_offline_never_reappears() -> Test {
    for deleted in [true, false] {
        let app = app()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        finish_model_offline(&app, &mut bot).await?;
        if deleted {
            // 补发的删除事件早于 RESUMED。
            bot.event(
                event(
                    "MESSAGE_DELETE",
                    json!({"id":"557","guild_id":"1","channel_id":"100"}),
                ),
                now(),
            )
            .await?;
        } else {
            bot.engine
                .settings
                .set(Scope::Channel(100), "enabled", &json!(false))?;
        }
        resume(&mut bot, now()).await?;
        if !deleted {
            bot.engine.settings.unset(Scope::Channel(100), "enabled")?;
        }
        resume(&mut bot, now() + 2.).await?;
        assert!(app.mock.sent(POSTS).is_empty());
        one_model_call(&app)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn expired_reply_is_skipped_without_blocking_a_new_mention() -> Test {
    let mut app = app()?;
    app.cfg.engine.pending_max_age_seconds = 90.;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    finish_model_offline(&app, &mut bot).await?;
    let later = now() + app.cfg.engine.pending_max_age_seconds + 1.;
    resume(&mut bot, later).await?;
    assert!(app.mock.sent(POSTS).is_empty());
    one_model_call(&app)?;
    bot.event(
        event("MESSAGE_CREATE", message(559, "<@999> 新点名")),
        later + 2.,
    )
    .await?;
    bot.drain().await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["message_reference"]["message_id"], "559");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn abandoned_followup_does_not_charge_the_original_mention_again() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.answer.borrow_mut() = Some(json!({
        "actions":[{"type":"who","name":"小明"}]
    }));
    finish_model_offline(&app, &mut bot).await?;
    let late = app.at + 125.;
    bot.tick(late).await?;
    resume(&mut bot, late + 1.).await?;
    assert!(app.mock.sent(POSTS).is_empty());
    one_model_call(&app)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn expired_followup_does_not_consume_a_new_replayed_mention() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.answer.borrow_mut() = Some(json!({
        "actions":[{"type":"who","name":"小明"}]
    }));
    finish_model_offline(&app, &mut bot).await?;
    // 网关补发的新点名还没有参与旧轮，不能和过期的查询一起被消费。
    let late = app.at + 125.;
    bot.event(event("MESSAGE_CREATE", message(564, "<@999> 新问题")), late)
        .await?;
    resume(&mut bot, late + 1.).await?;
    assert_eq!(app.mock.prompts.borrow().len(), 2);
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["message_reference"]["message_id"], "564");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn private_receipt_waits_for_a_fresh_member_check_before_writing_history() -> Test {
    for outcome in ["member", "left", "expired", "shutdown"] {
        let app = app()?;
        app.db.switch_dm(900, 11, 1)?;
        app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", dm(563)), app.at).await?;
        bot.tick(app.at + 12.).await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        bot.event(event("DISCONNECTED", Value::Null), app.at + 13.)
            .await?;
        *app.mock.primary.borrow_mut() = Some(DiscordError {
            status: Some(503),
            code: None,
        });
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        let posts = "/channels/900/messages";
        assert!(app.mock.sent(posts).is_empty());
        assert!(app.db.record_turns(900)?.is_empty());
        *app.mock.primary.borrow_mut() = (outcome == "left").then_some(DiscordError {
            status: Some(404),
            code: Some(10007),
        });
        match outcome {
            "shutdown" => bot.shutdown().await?,
            "expired" => resume(&mut bot, app.at + 140.).await?,
            _ => resume(&mut bot, now()).await?,
        }
        let expected = usize::from(outcome == "member");
        assert_eq!(app.mock.sent(posts).len(), expected, "{outcome}");
        assert_eq!(app.db.record_turns(900)?.len(), expected * 2, "{outcome}");
        one_model_call(&app)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn dm_waiting_for_rate_limit_rechecks_membership_after_resume() -> Test {
    let posts = "/channels/900/messages";
    for member in [true, false] {
        let app = app()?;
        app.db.switch_dm(900, 11, 1)?;
        app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", dm(561)), app.at).await?;
        bot.tick(app.at + 12.).await?;
        // 已通过成员检查，尚未向 Discord 提交写入。
        app.mock
            .paused
            .interrupt("before-message-post", bot.drain())
            .await?;
        bot.event(event("DISCONNECTED", Value::Null), app.at + 13.)
            .await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(app.mock.sent(posts).is_empty());
        if !member {
            *app.mock.primary.borrow_mut() = Some(DiscordError {
                status: Some(404),
                code: Some(10007),
            });
        }
        resume(&mut bot, now()).await?;
        resume(&mut bot, now() + 2.).await?;
        assert_eq!(app.mock.sent(posts).len(), usize::from(member));
        one_model_call(&app)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn expired_session_or_shutdown_cancels_the_unsent_confirmation_but_a_new_session_sends_it()
-> Test {
    for end in ["expired", "ready", "shutdown"] {
        let app = app()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        *app.mock.answer.borrow_mut() = Some(json!({
            "actions":[{"type":"remind","text":"提醒内容","minutes":30}]
        }));
        finish_model_offline(&app, &mut bot).await?;
        let id: i64 = app.db.connection().query_row(
            "SELECT id FROM reminders WHERE status='pending'",
            [],
            |row| row.get(0),
        )?;
        match end {
            "expired" => {
                // 反复重连失败不延长首个断线窗口。
                bot.event(event("DISCONNECTED", Value::Null), app.at + 115.)
                    .await?;
                bot.tick(app.at + 122.).await?;
                assert_eq!(app.db.reminder(id)?.unwrap().status, "cancelled");
                resume(&mut bot, app.at + 123.).await?;
            }
            "ready" => {
                let ready = json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"}]});
                bot.event(event("READY", ready), now()).await?;
                bot.drain().await?;
                // 服务器的快照还没到，先等着。
                assert!(app.mock.sent(POSTS).is_empty());
                bot.event(event("GUILD_CREATE", guild(1)), now()).await?;
                bot.drain().await?;
                assert_eq!(app.db.reminder(id)?.unwrap().status, "pending");
                assert_eq!(app.mock.sent(POSTS).len(), 1);
                one_model_call(&app)?;
                continue;
            }
            _ => bot.shutdown().await?,
        }
        assert_eq!(app.db.reminder(id)?.unwrap().status, "cancelled");
        assert!(app.mock.sent(POSTS).is_empty());
        one_model_call(&app)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn reconnect_before_rate_limit_ends_preserves_the_original_mention_once() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(562, "<@999> 你好")), app.at)
        .await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at + 1.)
        .await?;
    bot.event(event("RESUMED", json!({})), app.at + 2.).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    resume(&mut bot, now()).await?;
    let posted = app.mock.sent(POSTS);
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["message_reference"]["message_id"], "562");
    assert_eq!(posted[0]["allowed_mentions"]["replied_user"], true);
    one_model_call(&app)
}

// REST 已收到写入，模拟回执丢失。此时无法确认消息是否送达。
#[derive(Clone)]
struct LostAck(Mock);

impl Api for LostAck {
    async fn call_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        assert!(valid(Submission::Unsent));
        let result = self.call(method, path, body).await;
        if result.is_err() && method == "POST" && path == POSTS {
            // 丢了第一次回执，再次提交前连接已经失效。不能把它当成从没尝试发送。
            assert!(!valid(Submission::Uncertain));
        }
        result
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        let result = self.0.call(method, path, body).await?;
        if method == "POST" && path == POSTS {
            return Err(DiscordError::default());
        }
        Ok(result)
    }
    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn missing_ack_during_disconnect_never_retries_a_submitted_post() -> Test {
    let app = app()?;
    let svc = app.services();
    let mut bot = Bot::new(
        Engine::new(&app.db, &app.cfg, Some(77))?.with_roll(|| 1.),
        &app.db,
        &app.cfg,
        &svc,
        &app.http,
        LostAck(app.mock.clone()),
        policy(),
    )?;
    bot.event(
        event(
            "READY",
            json!({"user":{"id":"999","username":"小D","bot":true},"guilds":[{"id":"1"}]}),
        ),
        app.at,
    )
    .await?;
    bot.event(event("GUILD_CREATE", guild(1)), app.at).await?;
    bot.event(event("MESSAGE_CREATE", message(560, "<@999> 在吗")), app.at)
        .await?;
    app.mock.paused.interrupt(POSTS, bot.drain()).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at + 1.)
        .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    resume(&mut bot, now()).await?;
    resume(&mut bot, now() + 2.).await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    assert_eq!(app.db.record_turns(100)?.len(), 2);
    one_model_call(&app)
}
