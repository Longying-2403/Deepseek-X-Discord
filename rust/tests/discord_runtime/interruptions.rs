//! 重新登录、服务器暂时出故障、帖子归档时，已经收到的点名和写好的回复都不能丢。
use super::*;

const POSTS: &str = "/channels/100/messages";

fn everywhere() -> Restrictions {
    Restrictions {
        channels: vec![],
        ..policy()
    }
}
fn thread() -> Value {
    json!({"id":"150","guild_id":"1","type":11,"name":"旧帖子","parent_id":"100",
        "thread_metadata":{"archived":true}})
}
fn in_thread(mid: u64, text: &str) -> Value {
    let mut m = message(mid, text);
    m["channel_id"] = "150".into();
    m
}
fn contents(posts: &[Value]) -> Vec<&str> {
    posts.iter().filter_map(|m| m["content"].as_str()).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_session_keeps_the_reply_in_flight_and_the_question_behind_it() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(700, "<@999> 一问")), now())
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(event("MESSAGE_CREATE", message(701, "<@999> 二问")), now())
        .await?;
    // 会话失效：重新登录，服务器的快照稍后才到。
    bot.event(event("DISCONNECTED", Value::Null), now()).await?;
    let ready =
        json!({"user":{"id":"999","username":"小D","bot":true},"guilds":[{"id":"1"},{"id":"2"}]});
    bot.event(event("READY", ready), now()).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    bot.tick(now()).await?;
    bot.event(event("GUILD_CREATE", guild(1)), now()).await?;
    bot.drain().await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["message_reference"]["message_id"], "700");
    assert_eq!(sent[1]["message_reference"]["message_id"], "701");
    assert_eq!(app.mock.prompts.borrow().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn check_b404_outage_deadlines_are_independent() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let t = now();
    bot.event(
        event("GUILD_DELETE", json!({"id":"2","unavailable":true})),
        t - 118.,
    )
    .await?;
    bot.event(event("MESSAGE_CREATE", message(710, "<@999> 在吗")), t)
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        t,
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    bot.event(event("GUILD_CREATE", guild(1)), t + 3.).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent(POSTS).len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn gateway_resume_does_not_release_a_paused_guild_or_extend_its_deadline() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let t = now();
    bot.event(event("MESSAGE_CREATE", message(740, "<@999> 先问")), t)
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        t,
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;

    let mut other = message(741, "<@999> 后问");
    other["guild_id"] = "2".into();
    other["channel_id"] = "200".into();
    bot.event(event("MESSAGE_CREATE", other), t + 90.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(event("DISCONNECTED", Value::Null), t + 91.)
        .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    bot.event(event("RESUMED", json!({})), t + 95.).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent("/channels/200/messages").len(), 1);
    assert!(app.mock.sent(POSTS).is_empty());
    // 同一服务器重复报告故障不能重置计时。
    bot.event(
        event("GUILD_CREATE", json!({"id":"1","unavailable":true})),
        t + 110.,
    )
    .await?;
    bot.event(event("GUILD_CREATE", guild(1)), t + 121.).await?;
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    assert_eq!(app.mock.prompts.borrow().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_session_waiting_for_snapshots_keeps_the_gateway_deadline() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let t = now();
    bot.event(event("MESSAGE_CREATE", message(745, "<@999> 旧问题")), t)
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(event("DISCONNECTED", Value::Null), t).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let ready = json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"},{"id":"2"}]});
    bot.event(event("READY", ready), t + 118.).await?;
    bot.event(event("GUILD_CREATE", guild(2)), t + 119.).await?;
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    bot.event(event("GUILD_CREATE", guild(1)), t + 120.).await?;
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn guild_timeout_settles_only_its_own_private_receipt() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(742)), app.at).await?;
    bot.tick(app.at + 12.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    let t = app.at + 13.;
    bot.event(
        event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
        t,
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let mut other = message(743, "<@999> 另一服");
    other["guild_id"] = "2".into();
    other["channel_id"] = "200".into();
    bot.event(event("MESSAGE_CREATE", other), t + 118.).await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(
        event("GUILD_DELETE", json!({"id":"2","unavailable":true})),
        t + 118.,
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    bot.tick(t + 120.).await?;
    for gid in [1, 2] {
        bot.event(event("GUILD_CREATE", guild(gid)), t + 121.)
            .await?;
    }
    bot.drain().await?;
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    assert!(app.db.record_turns(900)?.is_empty());
    assert_eq!(app.mock.sent("/channels/200/messages").len(), 1);
    assert_eq!(app.mock.prompts.borrow().len(), 2);
    let calls: i64 = app.db.connection().query_row(
        "SELECT COUNT(*) FROM usage WHERE channel_id = 900 AND outcome = 'discarded'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(calls, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn guild_paused_before_rest_submission_waits_only_until_its_deadline() -> Test {
    for elapsed in [2., 120.] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", message(744, "<@999> 在吗")), app.at)
            .await?;
        app.mock
            .paused
            .interrupt("before-guild-post", bot.drain())
            .await?;
        let t = now();
        bot.event(
            event("GUILD_DELETE", json!({"id":"1","unavailable":true})),
            t,
        )
        .await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(app.mock.sent(POSTS).is_empty());
        bot.event(event("GUILD_CREATE", guild(1)), t + elapsed)
            .await?;
        bot.drain().await?;
        assert_eq!(app.mock.sent(POSTS).len(), usize::from(elapsed < 120.));
        assert_eq!(app.mock.prompts.borrow().len(), 1);
    }
    Ok(())
}

/// 回复在发送队列里等的时候，连通的另一个频道有人删了消息：没提到它的照常发，提到了的不发，但要加个记号。
#[tokio::test(flavor = "current_thread")]
async fn a_linked_message_deleted_at_the_send_queue_only_holds_back_its_quote() -> Test {
    for (original, text, quoting) in [
        ("我家在南京路八号", "没聊什么，@小明 自己看", false),
        ("我家在南京路八号", "小明说我家在南京路八号", true),
        ("待撤回", "小明说待撤回", true),
        (
            "活动要提前到场，请不要迟到，签到暗号是紫荆花园",
            "暗号是紫荆花园",
            true,
        ),
    ] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.engine.link_channels(100, 200, now())?;
        let mut other = message(600, original);
        other["channel_id"] = "200".into();
        other["guild_id"] = "2".into();
        other["mentions"] = json!([]);
        bot.event(event("MESSAGE_CREATE", other), now()).await?;
        let answer = json!({"actions":[{"type":"reply","messages":[text]}]});
        app.mock.answer.replace(Some(answer));
        let ask = message(601, "<@999> 他们在聊什么");
        bot.event(event("MESSAGE_CREATE", ask), now()).await?;
        app.mock
            .paused
            .interrupt("before-guild-post", bot.drain())
            .await?;
        assert!(app.mock.prompts.borrow()[0].to_string().contains(original));
        let gone = json!({"id":"600","channel_id":"200","guild_id":"2"});
        bot.event(event("MESSAGE_DELETE", gone), now()).await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        let posts = app.mock.sent(POSTS);
        let marks = app
            .mock
            .calls
            .borrow()
            .iter()
            .filter(|c| c[0] == "PUT")
            .count();
        assert_eq!((posts.len(), marks), if quoting { (0, 1) } else { (1, 0) });
        if !quoting {
            // 名字照样换成提醒，不能因为别处的删除少了这一步。
            assert!(contents(&posts)[0].contains("<@11>"));
        }
        assert_eq!(app.mock.prompts.borrow().len(), 1);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_guild_outage_holds_its_replies_without_touching_other_guilds() -> Test {
    for removed in [false, true] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        bot.event(event("MESSAGE_CREATE", message(710, "<@999> 在吗")), now())
            .await?;
        app.mock.paused.interrupt("model", bot.drain()).await?;
        let gone = json!({"id":"1","unavailable":(!removed).then_some(true)});
        bot.event(event("GUILD_DELETE", gone), now()).await?;
        app.mock.paused.release.notify_one();
        let mut other = message(711, "<@999> 这边呢");
        other["guild_id"] = "2".into();
        other["channel_id"] = "200".into();
        bot.event(event("MESSAGE_CREATE", other), now()).await?;
        bot.drain().await?;
        assert!(app.mock.sent(POSTS).is_empty());
        assert_eq!(app.mock.sent("/channels/200/messages").len(), 1);

        bot.event(event("GUILD_CREATE", guild(1)), now()).await?;
        bot.drain().await?;
        // 被移出的服务器不再发，只是出故障的恢复后照常发。
        assert_eq!(app.mock.sent(POSTS).len(), usize::from(!removed));
        assert_eq!(app.mock.prompts.borrow().len(), 2);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_long_outage_drops_the_old_reply_but_answers_new_questions() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", message(720, "<@999> 旧问题")),
        now(),
    )
    .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    let gone = json!({"id":"1","unavailable":true});
    bot.event(event("GUILD_DELETE", gone), now()).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    bot.tick(now() + 130.).await?;
    bot.event(event("GUILD_CREATE", guild(1)), now() + 200.)
        .await?;
    bot.drain().await?;
    assert!(app.mock.sent(POSTS).is_empty());
    bot.event(
        event("MESSAGE_CREATE", message(721, "<@999> 新问题")),
        now(),
    )
    .await?;
    bot.drain().await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["message_reference"]["message_id"], "721");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn an_archived_thread_can_be_answered_commanded_and_cleaned() -> Test {
    let app = App::new()?;
    app.mock
        .rooms
        .borrow_mut()
        .insert("/channels/150".into(), thread());
    let svc = app.services();
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    // 归档后有人叫它：先查这是哪个帖子，再照常回。
    bot.event(
        event("MESSAGE_CREATE", in_thread(730, "<@999> 还记得吗")),
        now(),
    )
    .await?;
    bot.drain().await?;
    let sent = app.mock.sent("/channels/150/messages");
    assert_eq!(contents(&sent), ["收到啦"]);
    let turns = app.db.record_turns(150)?;
    assert!(turns[0].content.to_string().contains("还记得吗"));

    // 重启以后又归档了：命令自带频道资料，删消息只看记录。
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    let gone = json!({"id":"730","channel_id":"150","guild_id":"1"});
    bot.event(event("MESSAGE_DELETE", gone), now()).await?;
    let turns = app.db.record_turns(150)?;
    assert!(!turns[0].content.to_string().contains("还记得吗"));
    let mut status = command(731);
    status["channel_id"] = "150".into();
    status["channel"] = thread();
    bot.event(event("INTERACTION_CREATE", status), now())
        .await?;
    let replies = app.mock.sent("/interactions/731/test-callback/callback");
    assert_eq!(replies.len(), 1);
    let asked = app.mock.calls.borrow();
    let asked = asked.iter().filter(|c| c[1] == "/channels/150").count();
    assert_eq!(asked, 1);
    Ok(())
}

/// 第一次没查到这是哪个频道：消息先留着，过几秒再查，不能当没看见。
#[tokio::test(flavor = "current_thread")]
async fn a_failed_thread_lookup_keeps_the_messages_and_tries_again() -> Test {
    for status in [503, 404] {
        let app = App::new()?;
        (app.mock.rooms.borrow_mut()).insert("/channels/150".into(), thread());
        app.mock.refuse("/channels/150", &[status]);
        let svc = app.services();
        let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
        let at = now();
        for (mid, text) in [(732, "说的是上周那本书"), (733, "算了不说了")] {
            let mut chat = in_thread(mid, text);
            chat["mentions"] = json!([]);
            bot.event(event("MESSAGE_CREATE", chat), at).await?;
        }
        let call = in_thread(734, "<@999> 还记得吗");
        bot.event(event("MESSAGE_CREATE", call), at).await?;
        let gone = json!({"id":"733","channel_id":"150","guild_id":"1"});
        bot.event(event("MESSAGE_DELETE", gone), at).await?;
        bot.drain().await?;
        assert!(app.mock.prompts.borrow().is_empty());
        for later in [3., 6.] {
            bot.tick(at + later).await?;
            bot.drain().await?;
        }
        let asked = |app: &App| {
            let calls = app.mock.calls.borrow();
            calls.iter().filter(|c| c[1] == "/channels/150").count()
        };
        if status == 404 {
            // 真的没有这个频道，或者看不到：不再问，也不回。
            assert_eq!((asked(&app), app.mock.prompts.borrow().len()), (1, 0));
            continue;
        }
        assert_eq!(asked(&app), 2);
        assert_eq!(
            contents(&app.mock.sent("/channels/150/messages")),
            ["收到啦"]
        );
        let prompt = app.mock.prompts.borrow()[0].to_string();
        assert!(prompt.contains("还记得吗") && prompt.contains("上周那本书"));
        assert!(!prompt.contains("算了不说了"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_reminder_set_in_an_archived_thread_still_arrives() -> Test {
    let app = App::new()?;
    app.mock
        .rooms
        .borrow_mut()
        .insert("/channels/150".into(), thread());
    let at = now();
    let id = app.db.add_reminder(&Reminder {
        channel_id: 150,
        say: Some("该交表啦".into()),
        ..due(at - 1.)
    })?;
    let svc = app.services();
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    bot.tick(now()).await?;
    bot.drain().await?;
    bot.tick(now() + 5.).await?;
    bot.drain().await?;
    let sent = app.mock.sent("/channels/150/messages");
    assert_eq!(sent.len(), 1);
    assert!(sent[0]["content"].to_string().contains("该交表啦"));
    assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_nickname_is_used_from_the_next_round() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let renamed = json!({"guild_id":"1","user":{"id":"999"},"nick":"团子","roles":[]});
    bot.event(event("GUILD_MEMBER_UPDATE", renamed), now())
        .await?;
    bot.event(
        event("MESSAGE_CREATE", message(740, "<@999> 你叫什么")),
        now(),
    )
    .await?;
    bot.drain().await?;
    assert!(app.mock.prompts.borrow()[0].to_string().contains("团子"));
    Ok(())
}

/// 对方停下 3 秒就答，不等 5 秒一次的检查。
#[tokio::test(flavor = "current_thread")]
async fn a_private_question_is_answered_as_soon_as_the_other_side_pauses() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let start = std::time::Instant::now();
    tx.send(event("MESSAGE_CREATE", dm(750))).await?;
    let answered = async {
        while app.mock.prompts.borrow().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        done = bot.run_events(&mut rx) => panic!("事件循环提前结束 {done:?}"),
        () = answered => {}
    }
    let waited = start.elapsed().as_secs_f64();
    assert!((2.9..4.).contains(&waited), "等了 {waited} 秒");
    Ok(())
}

/// 一个频道的记录写不进去，不能带着别的服务器一起退出。叫它的人看得到 ⚠️。
#[tokio::test(flavor = "current_thread")]
async fn one_failing_channel_does_not_stop_the_others() -> Test {
    let app = App::new()?;
    app.db.connection().execute_batch(
        "CREATE TRIGGER broken BEFORE INSERT ON turns WHEN NEW.channel_id=100
         BEGIN SELECT RAISE(ABORT, '写不进去'); END;",
    )?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    tx.send(event("MESSAGE_CREATE", message(760, "<@999> 一问")))
        .await?;
    let mut other = message(761, "<@999> 二问");
    other["guild_id"] = "2".into();
    other["channel_id"] = "200".into();
    tx.send(event("MESSAGE_CREATE", other)).await?;
    let warned = |calls: &[Value]| {
        calls.iter().any(|c| {
            let path = c[1].as_str().unwrap_or_default();
            path.starts_with("/channels/100/messages/760/reactions/")
        })
    };
    let settled = async {
        while app.mock.sent("/channels/200/messages").is_empty()
            || !warned(&app.mock.calls.borrow())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        done = bot.run_events(&mut rx) => panic!("整个进程跟着退出了 {done:?}"),
        done = timeout(Duration::from_secs(5), settled) => done?,
    }
    assert!(app.mock.sent(POSTS).is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn check_b404_local_delete_while_waiting_for_rest_cancels_post() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(731, "<@999> 问题")), now())
        .await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    bot.event(
        event(
            "MESSAGE_DELETE",
            json!({"id":"731","channel_id":"100","guild_id":"1"}),
        ),
        now(),
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(
        app.mock.sent(POSTS).is_empty(),
        "已提交 {:?}",
        app.mock.sent(POSTS)
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn reminder_withdrawal_only_cancels_a_card_before_the_post() -> Test {
    for (pause, submitted) in [("before-guild-post", false), (POSTS, true)] {
        let app = App::new()?;
        let svc = app.services();
        let mut bot = app.online(&svc, policy()).await?;
        app.mock.answer.replace(Some(json!({"actions":[
            {"type":"remind","text":"面试","minutes":10}
        ]})));
        bot.event(
            event("MESSAGE_CREATE", message(732, "<@999> 十分钟后提醒我面试")),
            now(),
        )
        .await?;
        app.mock.paused.interrupt(pause, bot.drain()).await?;
        bot.event(
            event(
                "MESSAGE_DELETE",
                json!({"id":"732","channel_id":"100","guild_id":"1"}),
            ),
            now(),
        )
        .await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert_eq!(app.mock.sent(POSTS).len(), usize::from(submitted));
        let reminder = app.db.reminder(1)?.expect("应已生成提醒");
        assert_eq!(
            reminder.status,
            if submitted { "pending" } else { "cancelled" }
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_a_queued_post_releases_the_next_question_without_a_tick() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", message(733, "<@999> 第一问")),
        now(),
    )
    .await?;
    app.mock
        .paused
        .interrupt("before-guild-post", bot.drain())
        .await?;
    bot.event(
        event("MESSAGE_CREATE", message(734, "<@999> 第二问")),
        now(),
    )
    .await?;
    bot.event(
        event(
            "MESSAGE_DELETE",
            json!({"id":"733","channel_id":"100","guild_id":"1"}),
        ),
        now(),
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let sent = app.mock.sent(POSTS);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["message_reference"]["message_id"], "734");
    assert_eq!(app.mock.prompts.borrow().len(), 2);
    Ok(())
}

/// 请求碰上故障正等着重试时，别处改设置、这里关功能、频道换分类、要带上的消息删了：
/// 都要给叫它的人一个答复，用的是现在的设置和记录。
async fn change_during_a_retry(change: &str) -> Test {
    use dsbot::settings::Scope;
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.engine
        .settings
        .set(Scope::Category(190), "persona", &json!("新分类的人设"))?;
    bot.engine.link_channels(100, 200, now())?;
    let mut other = message(749, "周六去爬山吗");
    other["channel_id"] = "200".into();
    other["guild_id"] = "2".into();
    other["mentions"] = json!([]);
    bot.event(event("MESSAGE_CREATE", other), now()).await?;
    app.mock.response.replace(Some((503, json!({}))));
    let ask = message(750, "<@999> 在吗");
    bot.event(event("MESSAGE_CREATE", ask), now()).await?;
    let work = timeout(Duration::from_millis(500), bot.drain());
    assert!(work.await.is_err());
    match change {
        "别的服务器" => drop(bot.engine.settings.set(
            Scope::Guild(2),
            "vision",
            &json!(false),
        )?),
        "这个服务器" => drop(bot.engine.settings.set(
            Scope::Guild(1),
            "vision",
            &json!(false),
        )?),
        "删消息" => {
            let gone = json!({"id":"749","channel_id":"200","guild_id":"2"});
            bot.event(event("MESSAGE_DELETE", gone), now()).await?;
        }
        _ => {
            let mut moved = guild(1)["channels"][0].clone();
            moved["guild_id"] = "1".into();
            moved["parent_id"] = "190".into();
            bot.event(event("CHANNEL_UPDATE", moved), now()).await?;
        }
    }
    bot.drain().await?;
    let posts = app.mock.sent(POSTS);
    assert_eq!(posts.len(), 1, "{change}：没有回");
    assert_eq!(posts[0]["message_reference"]["message_id"], "750");
    // 第一次没成的不算钱，之后只问了一次。
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 2);
    let sent = prompts[1].to_string();
    assert!(prompts[0].to_string().contains("周六去爬山吗"));
    assert_eq!(sent.contains("周六去爬山吗"), change != "删消息");
    assert_eq!(sent.contains("新分类的人设"), change == "换分类");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn settings_changed_elsewhere_during_a_retry_do_not_lose_the_question() -> Test {
    change_during_a_retry("别的服务器").await
}

#[tokio::test(flavor = "current_thread")]
async fn settings_changed_here_during_a_retry_do_not_lose_the_question() -> Test {
    change_during_a_retry("这个服务器").await
}

#[tokio::test(flavor = "current_thread")]
async fn a_channel_moved_during_a_retry_does_not_lose_the_question() -> Test {
    change_during_a_retry("换分类").await
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_deleted_during_a_retry_is_left_out_of_the_question() -> Test {
    change_during_a_retry("删消息").await
}

/// 帖子里的提醒到点了，后台正查着这是哪个频道，这时有人在里面叫它：等查到了再回，不能当没看见。
#[tokio::test(flavor = "current_thread")]
async fn a_question_waits_for_a_lookup_that_is_already_running() -> Test {
    let app = App::new()?;
    (app.mock.rooms.borrow_mut()).insert("/channels/150".into(), thread());
    let at = now();
    let id = app.db.add_reminder(&Reminder {
        channel_id: 150,
        ..due(at - 1.)
    })?;
    let svc = app.services();
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    bot.tick(at).await?;
    app.mock
        .paused
        .interrupt("/channels/150", bot.drain())
        .await?;
    let call = in_thread(751, "<@999> 还记得吗");
    bot.event(event("MESSAGE_CREATE", call), at).await?;
    app.mock.paused.release.notify_one();
    for later in [0., 3., 6.] {
        bot.drain().await?;
        bot.tick(at + later).await?;
    }
    bot.drain().await?;
    assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
    let sent = app.mock.sent("/channels/150/messages");
    assert!(contents(&sent).contains(&"收到啦"), "{sent:?}");
    let calls = app.mock.calls.borrow();
    assert_eq!(calls.iter().filter(|c| c[1] == "/channels/150").count(), 1);
    Ok(())
}

/// 重新登录后、服务器的快照到之前就检查了一次提醒：快照到了马上能发，不用等十分钟。
#[tokio::test(flavor = "current_thread")]
async fn a_thread_reminder_is_not_put_off_by_an_early_check_after_logging_in() -> Test {
    let app = App::new()?;
    (app.mock.rooms.borrow_mut()).insert("/channels/150".into(), thread());
    let at = now();
    let id = app.db.add_reminder(&Reminder {
        channel_id: 150,
        ..due(at - 1.)
    })?;
    let svc = app.services();
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    bot.event(event("DISCONNECTED", Value::Null), at).await?;
    let ready = json!({"user":{"id":"999","username":"小D","bot":true},"guilds":[{"id":"1"}]});
    bot.event(event("READY", ready), at).await?;
    bot.tick(at).await?;
    bot.drain().await?;
    bot.event(event("GUILD_CREATE", guild(1)), at + 1.).await?;
    for later in [2., 5.] {
        bot.tick(at + later).await?;
        bot.drain().await?;
    }
    assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
    Ok(())
}

/// 怎么都查不到是哪个频道，只好放弃：叫它的人至少看得到 ⚠️。
#[tokio::test(flavor = "current_thread")]
async fn giving_up_on_a_thread_leaves_a_warning() -> Test {
    let app = App::new()?;
    app.mock.refuse("/channels/150", &[503; 8]);
    let svc = app.services();
    let mut bot = app.online(&svc, everywhere()).await?.with_joined_guilds();
    let at = now();
    for (mid, text) in [(761, "<@999> 还记得吗"), (762, "<@999> 人呢")] {
        bot.event(event("MESSAGE_CREATE", in_thread(mid, text)), at)
            .await?;
    }
    for later in [3., 9., 25., 90., 95.] {
        bot.tick(at + later).await?;
        bot.drain().await?;
    }
    let calls = app.mock.calls.borrow();
    let warned = (calls.iter())
        .filter_map(|c| c[1].as_str())
        .filter(|path| path.contains("/reactions/"))
        .collect::<Vec<_>>();
    assert_eq!(warned.len(), 1);
    assert!(warned[0].starts_with("/channels/150/messages/762/"));
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}
