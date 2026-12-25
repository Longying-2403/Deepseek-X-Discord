//! 个人命令在 Discord 交互时限内只使用本次核验过的共同服务器。
use super::*;

#[derive(Clone)]
struct Members {
    mock: Mock,
    seen: Rc<RefCell<Vec<u64>>>,
    missing_through: Rc<Cell<u64>>,
    active: Rc<Cell<usize>>,
    peak: Rc<Cell<usize>>,
    delay_ms: fn(u64) -> u64,
}

impl Api for Members {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        if method != "GET" {
            return self.mock.call(method, path, body).await;
        }
        let gid: u64 = path
            .strip_prefix("/guilds/")
            .unwrap()
            .strip_suffix("/members/11")
            .unwrap()
            .parse()
            .unwrap();
        self.seen.borrow_mut().push(gid);
        self.active.set(self.active.get() + 1);
        self.peak.set(self.peak.get().max(self.active.get()));
        let delay = (self.delay_ms)(gid);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.active.set(self.active.get() - 1);
        if gid == 1
            && let Some(err) = *self.mock.primary.borrow()
        {
            return Err(err);
        }
        if gid <= self.missing_through.get() {
            return Err(DiscordError {
                status: Some(404),
                code: Some(10007),
            });
        }
        Ok(json!({"user":{"id":"11"}}))
    }

    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

async fn online<'a>(
    app: &'a App,
    svc: &'a Services<'a, Mock>,
    count: u64,
    delay_ms: fn(u64) -> u64,
) -> rusqlite::Result<(Bot<'a, Members, Mock>, Members)> {
    let api = Members {
        mock: app.mock.clone(),
        seen: Default::default(),
        missing_through: Default::default(),
        active: Default::default(),
        peak: Default::default(),
        delay_ms,
    };
    let mut restrictions = policy();
    restrictions.guilds = (1..=count).collect();
    let mut bot = Bot::new(
        Engine::new(&app.db, &app.cfg, Some(77))?,
        &app.db,
        &app.cfg,
        svc,
        &app.http,
        api.clone(),
        restrictions,
    )?;
    bot.event(
        event("READY", json!({"user":{"id":"999","bot":true}})),
        app.at,
    )
    .await?;
    for gid in 1..=count {
        let mut data = guild(gid);
        // guild(9) 会创建与测试私信同号的频道，候选核验只需要服务器快照。
        data["channels"] = json!([]);
        data["name"] = format!("测试服 {gid:02}").into();
        bot.event(event("GUILD_CREATE", data), app.at).await?;
    }
    Ok((bot, api))
}

fn invoke(iid: u64, kind: u64, value: Option<&str>) -> Event {
    let option = match value {
        None => json!({"name":"个人提示词","type":1}),
        Some(s) => json!({"name":"服务器","type":1,"options":[
            {"name":"服务器","type":3,"value":s,"focused":kind==4}]}),
    };
    event(
        "INTERACTION_CREATE",
        json!({
            "id":iid,"type":kind,"channel_id":"900","channel":{"id":"900","type":1},
            "application_id":"999","token":"test-callback","user":{"id":"11"},
            "data":{"name":"ds-dm","options":[option]}
        }),
    )
}

fn response(app: &App, iid: u64) -> Value {
    app.mock
        .sent(&format!("/interactions/{iid}/test-callback/callback"))
        .remove(0)
}

fn status(iid: u64) -> Event {
    let mut state = invoke(iid, 2, None);
    state.data["data"]["options"] = json!([{"name":"状态","type":1}]);
    state
}

#[tokio::test(flavor = "current_thread")]
async fn bound_prompt_ignores_other_slow_guilds_even_when_ranked_51st() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 51)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 51, |_| 800).await?;
    bot.event(invoke(701, 2, None), app.at).await?;
    assert_eq!(response(&app, 701)["type"], 9);
    assert_eq!(*probes.seen.borrow(), [51]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn autocomplete_keeps_confirmed_members_in_rank_order_when_another_times_out() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 7, |gid| match gid {
        1 | 2 => 800,
        3 => 5000,
        _ => 20,
    })
    .await?;
    timeout(
        Duration::from_secs(3),
        bot.event(invoke(702, 4, Some("")), app.at),
    )
    .await??;
    let out = response(&app, 702);
    let ids = out["data"]["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["value"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["1", "2", "4", "5", "6", "7"]);
    assert!((2..=4).contains(&probes.peak.get()));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn autocomplete_prioritizes_binding_and_filters_names_before_the_limit() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 51)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 51, |_| 0).await?;
    bot.event(invoke(703, 4, Some("")), app.at).await?;
    let out = response(&app, 703);
    assert_eq!(out["data"]["choices"][0]["value"], "51");
    assert_eq!(out["data"]["choices"].as_array().unwrap().len(), 25);
    assert!(probes.seen.borrow().len() <= 50);
    probes.seen.borrow_mut().clear();
    bot.event(invoke(704, 4, Some("50")), app.at).await?;
    assert_eq!(response(&app, 704)["data"]["choices"][0]["value"], "50");
    assert_eq!(*probes.seen.borrow(), [50]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_name_and_id_are_checked_outside_the_shortlist() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 52, |_| 0).await?;
    bot.event(invoke(705, 2, Some("测试服 51")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((51, Some(900))));
    bot.event(invoke(706, 2, Some("52")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((52, Some(900))));
    assert_eq!(*probes.seen.borrow(), [51, 52]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_and_departed_bindings_never_expose_prompt_or_suggest_first_setup() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |_| 0).await?;
    bot.event(invoke(707, 2, None), app.at).await?;
    let unbound = response(&app, 707);
    assert!(unbound.to_string().contains("/ds-dm 服务器"));
    assert!(probes.seen.borrow().is_empty());
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "旧提示词内容")?;
    bot.event(invoke(708, 2, None), app.at).await?;
    assert_eq!(response(&app, 708)["type"], 9);
    for (iid, status, code) in [(709, 503, None), (710, 404, Some(10007))] {
        *app.mock.primary.borrow_mut() = Some(DiscordError {
            status: Some(status),
            code,
        });
        bot.event(invoke(iid, 2, None), app.at).await?;
        let denied = response(&app, iid);
        assert_eq!(denied["type"], 4);
        assert_ne!(denied, unbound);
        assert!(!denied.to_string().contains("旧提示词内容"));
        if status == 503 {
            assert!(denied.to_string().contains("稍后"));
        }
        assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    }
    assert_eq!(*probes.seen.borrow(), [1, 1, 1]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_same_name_check_never_switches_or_erases_history() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "保留原记录", app.at)?;
    let svc = app.services();
    let (mut bot, _) = online(&app, &svc, 2, |_| 0).await?;
    let mut duplicate = guild(2);
    duplicate["name"] = "测试服 01".into();
    bot.event(event("GUILD_CREATE", duplicate), app.at).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(invoke(711, 2, Some("测试服 01")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.db.channel_notes(900)?[0].1, "保留原记录");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn status_after_leaving_the_server_names_the_next_one_without_switching() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 3, |_| 0).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(404),
        code: Some(10007),
    });
    bot.event(status(720), app.at).await?;
    let out = response(&app, 720)["data"]["content"].clone();
    assert_eq!(
        out,
        "⚠️ 你已经不在私信原来用的「测试服 01」里了。下次私信时会改用「测试服 02」，私信记录会清空（也可以用 `/ds-dm 服务器` 自己选）。"
    );
    assert_eq!(probes.seen.borrow()[0], 1);
    assert_eq!(
        probes.seen.borrow().iter().filter(|&&gid| gid == 1).count(),
        1
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));

    // bot 自己被移出那个服务器：说的是另一个原因。
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at)
        .await?;
    bot.event(status(721), app.at).await?;
    let out = response(&app, 721)["data"]["content"].to_string();
    assert!(
        out.contains("⚠️ 它已经不在私信原来用的那个服务器里了。下次私信时会改用「测试服 02」"),
        "{out}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn ce_check_home_lookup_timeout() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |gid| if gid == 2 { 5000 } else { 0 }).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(404),
        code: Some(10007),
    });
    bot.event(status(780), app.at).await?;
    let out = response(&app, 780)["data"]["content"].to_string();
    assert_eq!(*probes.seen.borrow(), [1, 2]);
    assert!(
        out.contains("稍后重试") && !out.contains("现在没有别的"),
        "超时后：{out}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn ce_check_bot_removed_during_disconnect() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, _) = online(&app, &svc, 2, |_| 0).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at + 1.)
        .await?;
    bot.event(
        event(
            "READY",
            json!({"user":{"id":"999","bot":true},"guilds":[{"id":"2"}]}),
        ),
        app.at + 2.,
    )
    .await?;
    bot.event(event("GUILD_CREATE", guild(2)), app.at + 3.)
        .await?;
    bot.event(status(781), app.at + 4.).await?;
    let out = response(&app, 781)["data"]["content"].to_string();
    assert!(
        out.contains("它已经不在") && !out.contains("你已经不在"),
        "重连后：{out}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn status_does_not_skip_an_unverified_higher_ranked_server() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 3, |gid| if gid == 2 { 5000 } else { 0 }).await?;
    probes.missing_through.set(1);
    bot.event(status(782), app.at).await?;
    let out = response(&app, 782)["data"]["content"].to_string();
    assert!(
        out.contains("稍后重试") && !out.contains("测试服 03"),
        "{out}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn status_checks_fifty_other_servers_before_concluding_none() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 52, |_| 0).await?;
    probes.missing_through.set(50);
    bot.event(status(783), app.at).await?;
    assert!(
        response(&app, 783)["data"]["content"]
            .to_string()
            .contains("测试服 51")
    );
    assert_eq!(probes.seen.borrow().len(), 51);
    probes.missing_through.set(51);
    bot.event(status(784), app.at).await?;
    let partial = response(&app, 784)["data"]["content"].to_string();
    assert!(
        partial.contains("稍后重试") && !partial.contains("现在没有别的"),
        "{partial}"
    );
    bot.event(event("GUILD_DELETE", json!({"id":"52"})), app.at)
        .await?;
    bot.event(status(785), app.at).await?;
    let complete = response(&app, 785)["data"]["content"].to_string();
    assert!(complete.contains("现在没有别的"), "{complete}");
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_servers_need_a_snapshot_or_an_explicit_removal() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |_| 0).await?;
    probes.missing_through.set(1);
    let unavailable = |gid: u64| {
        event(
            "GUILD_DELETE",
            json!({"id":gid.to_string(),"unavailable":true}),
        )
    };
    bot.event(unavailable(2), app.at).await?;
    bot.event(status(786), app.at).await?;
    assert!(
        response(&app, 786)["data"]["content"]
            .to_string()
            .contains("稍后重试")
    );
    bot.event(unavailable(1), app.at).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at)
        .await?;
    bot.event(
        event(
            "READY",
            json!({"user":{"id":"999","bot":true},"guilds":[{"id":"2"}]}),
        ),
        app.at,
    )
    .await?;
    bot.event(event("GUILD_CREATE", guild(2)), app.at).await?;
    bot.event(status(787), app.at).await?;
    let out = response(&app, 787)["data"]["content"].to_string();
    assert!(
        out.contains("它已经不在") && !out.contains("你已经不在"),
        "{out}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn check_b404_unavailable_same_name_avoids_resetting_dm_history() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let mut conv = app.db.load_conversation(900, 1)?;
    app.db
        .append_round(&mut conv, json!("私信第一句"), "收到", &[], app.at, None)?;
    assert_eq!(app.db.record_turns(900)?.len(), 2);
    app.db.add_channel_note(900, "保留原记录", app.at)?;
    let svc = app.services();
    let (mut bot, _) = online(&app, &svc, 2, |_| 0).await?;
    let mut duplicate = guild(2);
    duplicate["name"] = "测试服 01".into();
    bot.event(event("GUILD_CREATE", duplicate), app.at).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        app.at,
    )
    .await?;
    bot.event(invoke(711, 2, Some("测试服 01")), app.at).await?;
    let state = (
        app.db.dm_home(11)?,
        app.db.channel_notes(900)?.len(),
        app.db.record_turns(900)?.len(),
    );
    assert_eq!(state, (Some((1, Some(900))), 1, 2));
    let out = response(&app, 711)["data"]["content"].to_string();
    assert!(out.contains("未切换") && out.contains("服务器 ID"), "{out}");

    // 自动补全提交的是明确的 ID，仍能有意选择在线的同名服。
    bot.event(invoke(712, 4, Some("测试服 01")), app.at).await?;
    assert_eq!(response(&app, 712)["data"]["choices"][0]["value"], "2");
    bot.event(invoke(713, 2, Some("2")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_guild_after_ready_blocks_name_until_snapshot_arrives() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |_| 0).await?;
    // 模拟新会话里尚未见过 1 的名字，只有 2 先发来了快照。
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at)
        .await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at)
        .await?;
    bot.event(
        event(
            "READY",
            json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"},{"id":"2"}]}),
        ),
        app.at,
    )
    .await?;
    let mut target = guild(2);
    target["name"] = "测试服 02".into();
    bot.event(event("GUILD_CREATE", target), app.at).await?;
    bot.event(invoke(790, 2, Some("测试服 02")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert!(probes.seen.borrow().is_empty());

    // 一旦能排除同名，即使 1 随后又暂时离线，也不妨碍按名选择 2。
    bot.event(event("GUILD_CREATE", guild(1)), app.at).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        app.at,
    )
    .await?;
    bot.event(invoke(791, 2, Some("测试服 02")), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert_eq!(*probes.seen.borrow(), [2]);
    Ok(())
}
