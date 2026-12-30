//! 有人在消息下面点表情：Discord 的事件怎么变成告诉它的那一行。
use super::*;

/// 小红在 100 号频道里点的。
fn reacted(kind: &str, mid: u64, emoji: &str) -> Value {
    json!([format!("MESSAGE_REACTION_{kind}"), {
        "user_id":"12","channel_id":"100","guild_id":"1","message_id":mid.to_string(),
        "emoji":{"id":null,"name":emoji},
        "member":{"user":{"id":"12","username":"xiaohong"},"nick":"小红"}
    }])
}
async fn send(bot: &mut Client<'_>, ev: Value, at: f64) -> Test {
    bot.event(event(ev[0].as_str().unwrap(), ev[1].clone()), at)
        .await?;
    bot.drain().await?;
    Ok(())
}
/// 小明说一句，返回这一轮给模型看的最后一条内容。
async fn say(app: &App, bot: &mut Client<'_>, m: Value, at: f64) -> Result<String, String> {
    let work = async {
        bot.event(event("MESSAGE_CREATE", m), at).await?;
        bot.tick(at + 5.).await?;
        bot.drain().await
    };
    work.await.map_err(|e| e.to_string())?;
    let prompts = app.mock.prompts.borrow();
    let last = prompts.last().unwrap()["messages"].as_array().unwrap();
    Ok(last.last().unwrap()["content"].as_str().unwrap().to_owned())
}
/// 它最近发出去的那条在 Discord 里的编号。
fn posted(app: &App) -> u64 {
    let calls = app.mock.calls.borrow();
    let at = calls
        .iter()
        .rposition(|c| c[0] == "POST" && c[1].as_str().unwrap().ends_with("/messages"));
    5001 + at.unwrap() as u64
}

#[tokio::test(flavor = "current_thread")]
async fn a_reaction_starts_nothing_and_is_mentioned_with_the_next_message() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    say(&app, &mut bot, message(501, "<@999> 说句话"), app.at).await?;
    let own = posted(&app);
    let calls = app.mock.calls.borrow().len();
    send(&mut bot, reacted("ADD", own, "👍"), app.at + 6.).await?;
    let mut custom = reacted("ADD", 501, "cry");
    custom[1]["emoji"]["id"] = "12345".into();
    send(&mut bot, custom, app.at + 6.).await?;
    // 它不记得的老消息，看事件里写的作者。
    let mut old = reacted("ADD", 77, "😂");
    old[1]["message_author_id"] = "999".into();
    send(&mut bot, old, app.at + 6.).await?;
    bot.tick(app.at + 7.).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert_eq!(app.mock.calls.borrow().len(), calls);
    let text = say(&app, &mut bot, message(502, "<@999> 再说一句"), app.at + 8.).await?;
    let line = "（有人在消息下面点了表情：小红给你说的「收到啦」点了 👍；小红给 #1 点了 :cry:；小红给你发的一条消息点了 😂）";
    assert!(text.lines().any(|l| l == line), "{text}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn bots_other_places_and_removed_reactions_do_not_count() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    say(&app, &mut bot, message(501, "<@999> 说句话"), app.at).await?;
    let own = posted(&app);
    // 管理员全部清掉、清掉一种，点了又自己收回。
    for (emoji, kind) in [
        ("👀", "REMOVE_ALL"),
        ("🔥", "REMOVE_EMOJI"),
        ("🎉", "REMOVE"),
    ] {
        send(&mut bot, reacted("ADD", own, emoji), app.at + 6.).await?;
        let mut gone = reacted(kind, own, emoji);
        if kind != "REMOVE" {
            gone[1]["user_id"] = Value::Null;
        }
        if kind == "REMOVE_ALL" {
            gone[1]["emoji"] = Value::Null;
        }
        send(&mut bot, gone, app.at + 6.).await?;
    }
    let change = |field: &str, value: Value| {
        let mut ev = reacted("ADD", own, "👍");
        ev[1][field] = value;
        ev
    };
    let robot = json!({"user":{"id":"33","username":"别的机器人","bot":true}});
    let mut other_bot = change("user_id", "33".into());
    other_bot[1]["member"] = robot;
    for ev in [
        change("user_id", "999".into()),
        other_bot,
        // 频道和服务器对不上、不在允许的频道里。
        change("guild_id", "2".into()),
        change("guild_id", Value::Null),
        change("channel_id", "101".into()),
        change("emoji", json!({"id":"5","name":null})),
        change("user_id", Value::Null),
    ] {
        send(&mut bot, ev, app.at + 6.).await?;
    }
    let text = say(&app, &mut bot, message(502, "<@999> 再说一句"), app.at + 8.).await?;
    assert!(!text.contains("点了表情"), "{text}");
    Ok(())
}

/// 刚重开，对方还没说过话，不知道叫什么。
#[tokio::test(flavor = "current_thread")]
async fn a_private_reaction_right_after_a_restart_has_no_name_yet() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let ev = json!(["MESSAGE_REACTION_ADD", {"user_id":"11","channel_id":"900","message_id":"77",
        "message_author_id":"999","emoji":{"id":null,"name":"❤️"}}]);
    send(&mut bot, ev, app.at).await?;
    let text = say(&app, &mut bot, dm(601), app.at + 1.).await?;
    let line = "（有人在消息下面点了表情：对方给你发的一条消息点了 ❤️）";
    assert!(text.lines().any(|l| l == line), "{text}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn in_private_only_the_partner_counts() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    say(&app, &mut bot, dm(601), app.at).await?;
    let own = posted(&app);
    for (uid, emoji) in [("12", "👎"), ("11", "❤️")] {
        let ev = json!(["MESSAGE_REACTION_ADD", {"user_id":uid,"channel_id":"900",
            "message_id":own.to_string(),"message_author_id":"999","emoji":{"id":null,"name":emoji}}]);
        send(&mut bot, ev, app.at + 6.).await?;
    }
    let text = say(&app, &mut bot, dm(602), app.at + 8.).await?;
    let line = "（有人在消息下面点了表情：小明给你说的「收到啦」点了 ❤️）";
    assert!(text.lines().any(|l| l == line), "{text}");
    Ok(())
}
