//! 模型请求交给传输层前后、收到回执后和退避中分别关停。
use super::*;
use dsbot::engine::budget::Budget;

fn count(db: &Store) -> rusqlite::Result<i64> {
    db.connection()
        .query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0))
}

#[tokio::test(flavor = "current_thread")]
async fn check_b404_missing_usage_is_not_a_free_request() -> Test {
    for (usage, estimated) in [
        (None, true),
        (Some(Value::Null), true),
        (Some(json!({})), true),
        (
            Some(json!({"prompt_tokens": 0, "completion_tokens": 0})),
            false,
        ),
        (
            Some(json!({"prompt_tokens": 10, "completion_tokens": 4})),
            false,
        ),
    ] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        let mut response = json!({"choices":[{"message":{"content":r#"{"actions":[{"type":"reply","messages":["收到"]}]}"#}}]});
        if let Some(usage) = usage {
            response["usage"] = usage;
        }
        app.mock.response.replace(Some((200, response)));
        bot.event(event("MESSAGE_CREATE", message(733, "<@999> 你好")), now())
            .await?;
        bot.drain().await?;
        assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
        assert_eq!(app.mock.prompts.borrow().len(), 1);
        assert_eq!(count(&app.db)?, 1);
        let (day, flag): (String, bool) =
            app.db
                .connection()
                .query_row("SELECT day, estimated FROM usage", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        let stats = app.db.day_stats(&day, Some(1), Some(100))?;
        assert_eq!(flag, estimated);
        assert_eq!(stats.estimates, u64::from(estimated));
        assert_eq!(stats.outcomes["reply"], 1);
        if estimated {
            assert!(stats.cost > 0. && stats.output > 0);
            assert_eq!(stats.hit_rate, None);
        } else if stats.output == 0 {
            assert_eq!(stats.cost, 0.);
        } else {
            assert_eq!((stats.miss, stats.output), (10, 4));
            assert!(stats.cost > 0.);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_before_dispatch_or_while_backing_off_never_estimates_usage() -> Test {
    for retry in [false, true] {
        let mut app = App::new()?;
        app.cfg.deepseek.max_retries = 1;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", message(981, "<@999> 在吗")), app.at)
            .await?;
        if retry {
            *app.mock.response.borrow_mut() = Some((429, json!({})));
            let run = bot.drain();
            tokio::pin!(run);
            assert!(futures_util::poll!(&mut run).is_pending());
            assert_eq!(app.mock.prompts.borrow().len(), 1);
            assert!(app.mock.response.borrow().is_none());
        }
        bot.shutdown().await?;
        assert_eq!(app.mock.prompts.borrow().len(), usize::from(retry));
        assert_eq!(count(&app.db)?, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn interrupted_request_survives_reopening_twice_without_duplicate_or_cache_hits() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("usage.sqlite3");
    let mut app = App::new()?;
    app.db = Store::open(&path)?;
    let day = Budget::new(&app.db, &app.cfg)?.day(now())?;
    let cost = {
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", message(982, "<@999> 在吗")), app.at)
            .await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        timeout(Duration::from_secs(2), bot.shutdown()).await??;
        assert_eq!(app.mock.prompts.borrow().len(), 1);
        assert!(app.db.record_turns(100)?.is_empty());
        assert_eq!(count(&app.db)?, 1);
        let total = app.db.day_stats(&day, Some(1), Some(100))?;
        assert_eq!(total.outcomes.get("uncertain"), Some(&1));
        assert!(total.cost > 0. && total.output > 0);
        assert_eq!(total.hit_rate, None);
        total.cost
    };
    drop(app);
    for _ in 0..2 {
        let db = Store::open(&path)?;
        assert_eq!(count(&db)?, 1);
        assert_eq!(db.channel_spent(&day, 100)?, cost);
        assert_eq!(db.spend_by_guild(&day)?[&1], cost);
        assert_eq!(db.day_stats(&day, None, None)?.outcomes["uncertain"], 1);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn known_usage_wins_if_shutdown_interrupts_the_dm_recheck() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(983)), app.at).await?;
    bot.tick(app.at + 12.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    *app.mock.response.borrow_mut() = Some((
        200,
        json!({
            "choices":[{"message":{"content":"已收到"}}],
            "usage":{"prompt_tokens":37, "prompt_cache_hit_tokens":9, "completion_tokens":11}
        }),
    ));
    app.mock.paused.release.notify_one();
    app.mock
        .paused
        .interrupt("/guilds/1/members/11", bot.drain())
        .await?;
    bot.shutdown().await?;
    assert!(app.db.record_turns(900)?.is_empty());
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    assert_eq!(count(&app.db)?, 1);
    let stats = app.db.day_stats(
        &Budget::new(&app.db, &app.cfg)?.day(now())?,
        Some(1),
        Some(900),
    )?;
    assert_eq!(stats.outcomes.get("discarded"), Some(&1));
    assert_eq!((stats.hit, stats.miss, stats.output), (9, 28, 11));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_preserves_an_interrupted_summary_separately_from_the_chat() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    for mid in 985..=987 {
        *app.mock.response.borrow_mut() = Some((
            200,
            json!({
                "choices":[{"message":{"content":r#"{"actions":[{"type":"reply","messages":["收到"]}]}"#}}],
                "usage":{"prompt_tokens":120000, "completion_tokens":11}
            }),
        ));
        bot.event(
            event("MESSAGE_CREATE", message(mid, "<@999> 问题")),
            app.at + (mid - 985) as f64,
        )
        .await?;
        bot.drain().await?;
    }
    assert_eq!(count(&app.db)?, 3);
    let history = app.db.record_turns(100)?;
    bot.tick(now()).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.shutdown().await?;
    assert_eq!(count(&app.db)?, 4);
    let summaries: u64 = app.db.connection().query_row(
        "SELECT COUNT(*) FROM usage WHERE kind='summary' AND outcome='uncertain' AND cost>0",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(summaries, 1);
    assert!(app.db.record_turns(100)? == history);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_ledger_prevents_submission() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    app.db.connection().execute_batch(
        "CREATE TRIGGER refuse_usage BEFORE INSERT ON usage BEGIN SELECT RAISE(ABORT,'no usage'); END;"
    )?;
    bot.event(event("MESSAGE_CREATE", message(984, "<@999> 在吗")), app.at)
        .await?;
    assert!(bot.drain().await.is_err());
    assert!(app.mock.prompts.borrow().is_empty());
    assert_eq!(count(&app.db)?, 0);
    Ok(())
}
