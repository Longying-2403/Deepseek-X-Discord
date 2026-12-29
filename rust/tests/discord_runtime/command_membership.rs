//! /ds 面板在 Discord 的交互时限内，只用这一次核验过的共同服务器。
use super::{
    membership::{open, personal, tap},
    *,
};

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

fn response(app: &App, iid: u64) -> Value {
    app.mock
        .sent(&format!("/interactions/{iid}/test-callback/callback"))
        .remove(0)
}
/// 首页上写的字。
fn home(app: &App, iid: u64) -> String {
    support::text(&response(app, iid))
}
/// 能选的服务器，按列出来的顺序。
fn choices(app: &App, iid: u64) -> Vec<String> {
    let page = response(app, iid);
    let options = support::options(&page);
    let ids = options.iter().map(|(_, o)| o["value"].as_str().unwrap());
    ids.map(str::to_owned).collect()
}
fn gone() -> DiscordError {
    DiscordError {
        status: Some(404),
        code: Some(10007),
    }
}
/// 暂时查不到他还在不在：不说他不在了，也不说会换到哪里。
fn unsure(text: &str) {
    assert!(text.contains("暂时查不到你还在不在那里"), "{text}");
    assert!(
        !text.contains("⚠️") && !text.contains("改用") && !text.contains("现在没有别的"),
        "{text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_bound_prompt_ignores_other_slow_guilds_even_when_ranked_51st() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 51)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 51, |_| 800).await?;
    bot.event(tap(701, "p8me:prompt"), app.at).await?;
    assert_eq!(response(&app, 701)["type"], 9);
    assert_eq!(*probes.seen.borrow(), [51]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn the_server_list_keeps_confirmed_ones_in_order_when_another_times_out() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 7, |gid| match gid {
        1 | 2 => 800,
        3 => 5000,
        _ => 20,
    })
    .await?;
    let list = bot.event(tap(702, "p8me:dm"), app.at);
    timeout(Duration::from_secs(3), list).await??;
    assert_eq!(choices(&app, 702), ["1", "2", "4", "5", "6", "7"]);
    assert!((2..=4).contains(&probes.peak.get()));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn the_server_list_starts_with_the_one_in_use_and_can_be_searched_by_name() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 51)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 51, |_| 0).await?;
    bot.event(tap(703, "p8me:dm"), app.at).await?;
    let listed = choices(&app, 703);
    assert_eq!((listed[0].as_str(), listed.len()), ("51", 25));
    assert!(probes.seen.borrow().len() <= 50);
    // 列不下，按名字找。只问名字对得上的。
    support::button(&response(&app, 703), "按名字找");
    bot.event(tap(704, "p8me:dm-search"), app.at).await?;
    probes.seen.borrow_mut().clear();
    let find = support::fill(&response(&app, 704), &["50"]);
    bot.event(personal(705, 5, find), app.at).await?;
    assert_eq!(choices(&app, 705), ["50"]);
    assert_eq!(*probes.seen.borrow(), [50]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn only_the_picked_server_is_checked_before_switching() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 52, |_| 0).await?;
    let pick = support::pick("p8me:dm-set", "52");
    bot.event(personal(706, 3, pick), app.at).await?;
    // 会清空聊天，先问一声。
    let ask = response(&app, 706);
    assert!(support::text(&ask).contains("把私信换到「测试服 52」？"));
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    let sure = support::button(&ask, "确认换过去")["custom_id"].as_str();
    bot.event(tap(707, sure.unwrap()), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((52, Some(900))));
    let mut seen = probes.seen.borrow().clone();
    seen.dedup();
    assert_eq!(seen, [52]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unavailable_and_departed_bindings_never_expose_the_prompt() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |_| 0).await?;
    bot.event(tap(707, "p8me:prompt"), app.at).await?;
    assert!(home(&app, 707).contains("先选好私信用哪个服务器"));
    assert!(probes.seen.borrow().is_empty());
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "旧提示词内容")?;
    bot.event(tap(708, "p8me:prompt"), app.at).await?;
    assert_eq!(response(&app, 708)["type"], 9);
    let down = DiscordError {
        status: Some(503),
        code: None,
    };
    for (iid, err, says) in [
        (709, down, "暂时查不到你在哪些服务器里"),
        (710, gone(), "你已经不在私信原来用的「测试服 01」里了"),
    ] {
        *app.mock.primary.borrow_mut() = Some(err);
        bot.event(tap(iid, "p8me:prompt"), app.at).await?;
        let denied = response(&app, iid).to_string();
        assert!(denied.contains(says), "{denied}");
        assert!(!denied.contains("旧提示词内容"));
        assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    }
    assert_eq!(*probes.seen.borrow(), [1, 1, 1, 2]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_check_never_switches_or_erases_history() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 2)?;
    app.db.add_channel_note(900, "保留原记录", app.at)?;
    let svc = app.services();
    let (mut bot, _) = online(&app, &svc, 2, |_| 0).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(503),
        code: None,
    });
    bot.event(tap(711, "p8me:dm-sure:1"), app.at).await?;
    let answer = response(&app, 711);
    assert!(answer.to_string().contains("这次没有改动"), "{answer}");
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert_eq!(app.db.channel_notes(900)?[0].1, "保留原记录");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn after_leaving_the_server_the_home_page_names_the_next_one_without_switching() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 3, |_| 0).await?;
    *app.mock.primary.borrow_mut() = Some(gone());
    bot.event(open(720), app.at).await?;
    let next = "下次私信时会改用「测试服 02」，私信聊天记录会清空，也可以现在就自己选。";
    let text = home(&app, 720);
    let why = "⚠️ 你已经不在私信原来用的「测试服 01」里了。";
    assert!(text.contains(&format!("{why}{next}")), "{text}");
    let seen = probes.seen.borrow().clone();
    assert_eq!(seen[0], 1);
    assert_eq!(seen.iter().filter(|&&gid| gid == 1).count(), 1);
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));

    // bot 自己被移出那个服务器：说的是另一个原因。
    bot.event(event("GUILD_DELETE", json!({"id":"1"})), app.at)
        .await?;
    bot.event(open(721), app.at).await?;
    let text = home(&app, 721);
    let why = "⚠️ 它已经不在私信原来用的那个服务器里了。";
    assert!(text.contains(&format!("{why}{next}")), "{text}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_slow_lookup_of_the_next_server_is_not_taken_for_none() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 2, |gid| if gid == 2 { 5000 } else { 0 }).await?;
    *app.mock.primary.borrow_mut() = Some(gone());
    bot.event(open(780), app.at).await?;
    unsure(&home(&app, 780));
    assert_eq!(*probes.seen.borrow(), [1, 2]);
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn being_removed_while_offline_is_noticed_after_reconnecting() -> Test {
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
    bot.event(open(781), app.at + 4.).await?;
    let text = home(&app, 781);
    assert!(
        text.contains("它已经不在") && !text.contains("你已经不在"),
        "重连后：{text}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn an_unverified_higher_ranked_server_is_not_skipped() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 3, |gid| if gid == 2 { 5000 } else { 0 }).await?;
    probes.missing_through.set(1);
    bot.event(open(782), app.at).await?;
    unsure(&home(&app, 782));
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn fifty_other_servers_are_checked_before_concluding_none() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let (mut bot, probes) = online(&app, &svc, 52, |_| 0).await?;
    probes.missing_through.set(50);
    bot.event(open(783), app.at).await?;
    assert!(home(&app, 783).contains("改用「测试服 51」"));
    assert_eq!(probes.seen.borrow().len(), 51);
    probes.missing_through.set(51);
    bot.event(open(784), app.at).await?;
    unsure(&home(&app, 784));
    bot.event(event("GUILD_DELETE", json!({"id":"52"})), app.at)
        .await?;
    bot.event(open(785), app.at).await?;
    let text = home(&app, 785);
    assert!(text.contains("现在没有别的"), "{text}");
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
    bot.event(open(786), app.at).await?;
    unsure(&home(&app, 786));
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
    bot.event(open(787), app.at).await?;
    let text = home(&app, 787);
    assert!(
        text.contains("它已经不在") && !text.contains("你已经不在"),
        "{text}"
    );
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

/// 两个服务器同名：选单里写明 ID，选了哪个就是哪个。
#[tokio::test(flavor = "current_thread")]
async fn servers_with_the_same_name_are_told_apart() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "保留原记录", app.at)?;
    let svc = app.services();
    let (mut bot, _) = online(&app, &svc, 3, |_| 0).await?;
    let mut twin = guild(2);
    twin["name"] = "测试服 01".into();
    bot.event(event("GUILD_CREATE", twin), app.at).await?;
    bot.event(tap(711, "p8me:dm"), app.at).await?;
    let page = response(&app, 711);
    let listed: Vec<_> = (support::options(&page).into_iter())
        .map(|(_, o)| (o["label"].as_str(), o["description"].as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            (Some("测试服 01"), Some("ID 1")),
            (Some("测试服 01"), Some("ID 2")),
            (Some("测试服 03"), None)
        ]
    );
    // 原来那个一时用不了，也不会把同名的另一个当成它。
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        app.at,
    )
    .await?;
    bot.event(open(712), app.at).await?;
    unsure(&home(&app, 712));
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.db.channel_notes(900)?.len(), 1);
    bot.event(tap(713, "p8me:dm-sure:2"), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    Ok(())
}
