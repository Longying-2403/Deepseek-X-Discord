//! 主人看得到的提醒：模型停用、说明没发出去、公告为什么没发。
use super::*;

/// 替身给 11 号开的私信频道。
const DM: &str = "/channels/901/messages";

/// 「测试服 2」的频道发不了消息，别的照常。
#[derive(Clone)]
struct Silent {
    mock: Mock,
    rejection: DiscordError,
    attempted: Rc<Cell<bool>>,
}

impl Api for Silent {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        if (method, path) == ("POST", "/channels/200/messages") {
            self.attempted.set(true);
            return Err(self.rejection);
        }
        self.mock.call(method, path, body).await
    }

    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

fn owner(iid: u64, kind: u64, data: Value) -> Event {
    event(
        "INTERACTION_CREATE",
        json!({"id":iid.to_string(),"type":kind,"application_id":"999","token":"test-callback",
            "guild_id":"1","channel_id":"100","channel":{"id":"100","type":0,"guild_id":"1"},
            "member":{"user":{"id":"77","username":"主人"},"permissions":"32"},"data":data}),
    )
}
fn callback(app: &App, iid: u64) -> Value {
    let path = format!("/interactions/{iid}/test-callback/callback");
    app.mock.sent(&path).remove(0)
}

#[tokio::test(flavor = "current_thread")]
async fn the_overview_says_when_the_model_is_out_of_credit() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let look = json!({"name":"dsowner"});
    bot.event(owner(901, 2, look.clone()), now()).await?;
    let before = support::text(&callback(&app, 901));
    assert!(before.contains("一共花了") && !before.contains("暂停中"));
    *app.mock.response.borrow_mut() = Some((402, json!({"error":{"message":"余额不足"}})));
    bot.event(event("MESSAGE_CREATE", message(902, "<@999> 在吗")), now())
        .await?;
    bot.drain().await?;
    bot.event(owner(903, 2, look), now()).await?;
    let after = support::text(&callback(&app, 903));
    assert!(
        after.contains("⚠️ DeepSeek 调用暂停中（余额不足或 key 无效，详见日志）"),
        "{after}"
    );
    Ok(())
}

async fn check_notice(change: Option<Event>, rejection: DiscordError, warning: &str) -> Test {
    let app = App::new()?;
    let svc = app.services();
    let attempted = Rc::new(Cell::new(false));
    let api = Silent {
        mock: app.mock.clone(),
        rejection,
        attempted: attempted.clone(),
    };
    let engine = Engine::new(&app.db, &app.cfg, Some(77))?;
    let mut bot = Bot::new(engine, &app.db, &app.cfg, &svc, &app.http, api, policy())?;
    let me = json!({"user":{"id":"999","bot":true}});
    bot.event(event("READY", me), now()).await?;
    for gid in [1, 2] {
        // 快照允许发送，确认后才出问题。
        let mut g = guild(gid);
        g["roles"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"50","permissions":"2048"}));
        g["members"][0]["roles"] = json!(["50"]);
        bot.event(event("GUILD_CREATE", g), now()).await?;
    }
    // 频道 100 已经选好，再选 200。
    let link = support::pick("p8owner:all:room-pick:0:2:100", "200");
    bot.event(owner(911, 3, link), now()).await?;
    let preview = callback(&app, 911);
    support::check(&preview);
    let sure = support::button(&preview, "确认连通")["custom_id"].as_str();
    let press = support::press(sure.unwrap());
    bot.event(owner(912, 3, press), now()).await?;
    let done = support::text(&callback(&app, 912));
    assert!(done.contains("✅ 已经连通：连通组 1 现在有"), "{done}");
    let should_send = change.is_none();
    if let Some(change) = change {
        bot.event(change, now()).await?;
    }
    bot.drain().await?;
    assert_eq!(attempted.get(), should_send);
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    // 另外告诉主人一句，面板不动：他可能已经点到别处去了。
    let told = app.mock.sent("/webhooks/999/test-callback");
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["flags"], 64);
    assert_eq!(
        told[0]["content"],
        format!("说明没有全部发出去：\n⚠️ {warning}")
    );
    let calls = app.mock.calls.borrow();
    assert!(calls.iter().all(|c| c[0] != "PATCH"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_link_notice_that_could_not_be_sent_is_reported_to_the_owner() -> Test {
    check_notice(
        None,
        DiscordError {
            status: Some(403),
            code: Some(50013),
        },
        "在「测试服 2」#茶室没能发出说明（Discord 拒绝了请求）。请检查发送权限并手动告知频道成员。",
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn a_channel_hidden_or_made_read_only_after_confirmation_is_skipped_without_posting() -> Test
{
    for change in [
        event(
            "CHANNEL_UPDATE",
            json!({"id":"200","guild_id":"2","nsfw":true}),
        ),
        event(
            "CHANNEL_UPDATE",
            json!({"id":"200","guild_id":"2","permission_overwrites":[
            {"type":1,"id":"999","allow":"0","deny":"2048"}]}),
        ),
        event(
            "GUILD_ROLE_UPDATE",
            json!({"guild_id":"2","role":{"id":"50","permissions":"0"}}),
        ),
        event(
            "GUILD_MEMBER_UPDATE",
            json!({"guild_id":"2","user":{"id":"999"},"roles":[]}),
        ),
    ] {
        check_notice(
            Some(change),
            DiscordError::default(),
            "在「测试服 2」#茶室没发说明（发送前频道状态或权限已变化）。请手动告知频道成员。",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_lost_notice_receipt_does_not_claim_a_permission_error() -> Test {
    check_notice(
        None,
        DiscordError::default(),
        "无法确认「测试服 2」#茶室的说明是否送达。请先检查该频道。",
    )
    .await
}

/// 写好一份只发私信的公告，停在给他看的那一页。返回「确认发送」的编号。
async fn written(app: &App, bot: &mut Client<'_>, iid: u64) -> String {
    let open = support::press("news:open:dm");
    bot.event(owner(iid, 3, open), now()).await.unwrap();
    let form = support::fill(&callback(app, iid), &["新功能", "能点歌了"]);
    bot.event(owner(iid + 1, 5, form), now()).await.unwrap();
    let page = callback(app, iid + 1);
    support::check(&page);
    let send = support::button(&page, "确认发送")["custom_id"].as_str();
    send.unwrap().to_owned()
}

/// 发公告之前核对：还是那一页、没过期、收件人没变过、没有别的正在发。每一份只发一遍。
#[tokio::test(flavor = "current_thread")]
async fn an_announcement_goes_out_once_and_only_from_a_fresh_page() -> Test {
    let app = App::new()?;
    app.db.switch_dm(901, 11, 1)?;
    app.db.connection().execute(
        "INSERT INTO turns(channel_id,role,content,created_at) VALUES(901,'user','\"早\"',?)",
        [now()],
    )?;
    let svc = app.services();
    let rules = Restrictions {
        channels: vec![100, 101],
        ..policy()
    };
    let mut bot = app.online(&svc, rules).await?;
    let send = written(&app, &mut bot, 920).await;
    let mut elsewhere = owner(922, 3, support::press(&send));
    elsewhere.data["channel_id"] = "101".into();
    elsewhere.data["channel"]["id"] = "101".into();
    let forged = owner(923, 3, support::press("news:send:0123456789abcdef"));
    let sent = || app.mock.sent(DM).len();
    for (iid, press) in [(922, elsewhere), (923, forged)] {
        bot.event(press, now()).await?;
        bot.drain().await?;
        let why = support::text(&callback(&app, iid));
        assert!(why.contains("过期了，或者已经处理过"), "{why}");
    }
    assert_eq!(sent(), 0);
    // 那两下没有把原来那一页弄丢。再按一次就是已经处理过。
    for iid in [924, 925] {
        bot.event(owner(iid, 3, support::press(&send)), now())
            .await?;
        bot.drain().await?;
        assert_eq!(sent(), 1);
    }
    assert!(support::text(&callback(&app, 925)).contains("已经处理过"));

    // 看过以后放了十分钟，或者有人这时说不收了：都不发，重新看一遍。
    let send = written(&app, &mut bot, 930).await;
    bot.event(owner(932, 3, support::press(&send)), now() + 601.)
        .await?;
    assert!(support::text(&callback(&app, 932)).contains("过期了"));
    let send = written(&app, &mut bot, 933).await;
    app.db.set_announce_off(11, true)?;
    bot.event(owner(935, 3, support::press(&send)), now())
        .await?;
    let why = support::text(&callback(&app, 935));
    assert!(why.contains("收件范围刚变过"), "{why}");
    app.db.set_announce_off(11, false)?;
    bot.drain().await?;
    assert_eq!(sent(), 1);

    // 一份还在发，另一份先等着。
    let send = written(&app, &mut bot, 936).await;
    app.mock.paused.path.set(Some(DM));
    bot.event(owner(938, 3, support::press(&send)), now())
        .await?;
    let send = written(&app, &mut bot, 939).await;
    bot.event(owner(941, 3, support::press(&send)), now())
        .await?;
    let why = support::text(&callback(&app, 941));
    assert!(why.contains("已有公告正在发送"), "{why}");
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(sent(), 2);
    Ok(())
}
