//! 主人看得到的提醒：模型停用、说明没发出去。
use super::*;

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
    let look = json!({"name":"dsowner","options":[{"name":"总览","type":1,"options":[]}]});
    bot.event(owner(901, 2, look.clone()), now()).await?;
    let before = callback(&app, 901)["data"]["content"].to_string();
    assert!(before.contains("花费总览") && !before.contains("暂停中"));
    *app.mock.response.borrow_mut() = Some((402, json!({"error":{"message":"余额不足"}})));
    bot.event(event("MESSAGE_CREATE", message(902, "<@999> 在吗")), now())
        .await?;
    bot.drain().await?;
    bot.event(owner(903, 2, look), now()).await?;
    let after = callback(&app, 903)["data"]["content"].to_string();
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
    let link = json!({"name":"dsowner","options":[{"name":"chatsync","type":2,"options":[
        {"name":"连通","type":1,"options":[
            {"name":"频道","type":3,"value":"100"},{"name":"连到","type":3,"value":"200"}]}]}]});
    bot.event(owner(911, 2, link), now()).await?;
    let preview = callback(&app, 911);
    let button = &preview["data"]["components"][0]["components"][0]["custom_id"];
    let press = json!({"custom_id":button,"component_type":2});
    bot.event(owner(912, 3, press), now()).await?;
    let done = callback(&app, 912)["data"]["content"].clone();
    assert!(
        done.as_str()
            .unwrap()
            .starts_with("已经连通：连通组 1 现在有"),
        "{done}"
    );
    let should_send = change.is_none();
    if let Some(change) = change {
        bot.event(change, now()).await?;
    }
    bot.drain().await?;
    assert_eq!(attempted.get(), should_send);
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    let calls = app.mock.calls.borrow();
    let edits: Vec<_> = calls.iter().filter(|c| c[0] == "PATCH").collect();
    assert_eq!(edits.len(), 1);
    assert_eq!(
        edits[0][1],
        "/webhooks/999/test-callback/messages/@original"
    );
    assert_eq!(
        edits[0][2]["content"],
        format!("{}\n⚠️ {warning}", done.as_str().unwrap())
    );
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
