//! 主人看得到的提醒：模型停用、说明没发出去。
use super::*;

/// 「测试服 2」的频道发不了消息，别的照常。
#[derive(Clone)]
struct Silent(Mock);

impl Api for Silent {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        if (method, path) == ("POST", "/channels/200/messages") {
            return Err(DiscordError {
                status: Some(403),
                code: Some(50013),
            });
        }
        self.0.call(method, path, body).await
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

#[tokio::test(flavor = "current_thread")]
async fn a_link_notice_that_could_not_be_sent_is_reported_to_the_owner() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let api = Silent(app.mock.clone());
    let engine = Engine::new(&app.db, &app.cfg, Some(77))?;
    let mut bot = Bot::new(engine, &app.db, &app.cfg, &svc, &app.http, api, policy())?;
    let me = json!({"user":{"id":"999","bot":true}});
    bot.event(event("READY", me), now()).await?;
    for gid in [1, 2] {
        bot.event(event("GUILD_CREATE", guild(gid)), now()).await?;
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
    bot.drain().await?;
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
        format!(
            "{}\n⚠️ 在「测试服 2」#茶室没能发出说明（多半是没有发消息的权限）：最好自己跟那边的人说一声。",
            done.as_str().unwrap()
        )
    );
    Ok(())
}
