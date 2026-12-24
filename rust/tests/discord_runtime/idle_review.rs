//! 同一轮定时检查中，每个共享会话只探测一次，连通关系变化后按新会话重新检查。
use super::*;
use dsbot::store::{CardStore, MemoryStore};
use rusqlite::trace::{TraceEvent, TraceEventCodes};

thread_local! {
    static PROBES: Cell<usize> = const { Cell::new(0) };
}

fn count_probes(event: TraceEvent<'_>) {
    if let TraceEvent::Stmt(_, sql) = event
        && sql.contains("FROM turns")
        && sql.contains("reviewed_upto FROM conversations")
    {
        PROBES.set(PROBES.get() + 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn linked_active_channels_share_one_review_probe_per_tick() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let engine = Engine::new(&app.db, &app.cfg, Some(77))?
        .with_memory(&cards, &mem, app.at)?
        .with_roll(|| 1.);
    let mut bot = Bot::new(
        engine,
        &app.db,
        &app.cfg,
        &svc,
        &app.http,
        app.mock.clone(),
        policy(),
    )?;
    let ready = json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"},{"id":"2"}]});
    bot.event(event("READY", ready), app.at).await?;
    for gid in [1, 2] {
        bot.event(event("GUILD_CREATE", guild(gid)), app.at).await?;
    }
    bot.engine.link_channels(100, 200, app.at)?;
    for gid in [1, 2] {
        let mut msg = message(600 + gid, "只作为背景");
        msg["mentions"] = json!([]);
        msg["guild_id"] = gid.to_string().into();
        msg["channel_id"] = (gid * 100).to_string().into();
        bot.event(event("MESSAGE_CREATE", msg), app.at).await?;
    }
    let at = app.at + app.cfg.engine.review_idle_seconds + 30.;
    PROBES.set(0);
    app.db
        .connection()
        .trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_probes));
    bot.tick(at).await?;
    // 共用的那份只查一次。两个频道连通以前各自的那份隔很久才看一次。
    assert_eq!(PROBES.get(), 3);
    bot.tick(at + 5.).await?;
    assert_eq!(PROBES.get(), 4);
    bot.engine.unlink_channel(100, at + 6.)?;
    PROBES.set(0);
    bot.tick(at + 10.).await?;
    assert_eq!(PROBES.get(), 2);
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}
