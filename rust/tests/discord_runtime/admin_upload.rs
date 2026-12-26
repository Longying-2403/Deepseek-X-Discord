//! A 服的表情包下载停在 HTTP 替身里，B 服仍应处理交互、点名与定时任务。
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsbot::files::MemeLibrary;
use std::path::Path;

const IMAGE: &str = "https://cdn.discordapp.com/attachments/100/17/card.png";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAECAIAAAA8r+mnAAAAEklEQVR4nGP8z4AdMOEQJ0MCAGSRAQfIidsoAAAAAElFTkSuQmCC";
const UPLOAD: &str = "/interactions/701/test-callback/callback";
const STATUS: &str = "/interactions/702/test-callback/callback";
const POSTS: &str = "/channels/200/messages";
const MEMBER: &str = "/guilds/1/members/11";

#[derive(Clone)]
struct Network {
    mock: Mock,
    manager: Rc<Cell<bool>>,
    changed: Rc<Notify>,
}

impl Api for Network {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        if method == "GET" && path == MEMBER {
            self.mock
                .calls
                .borrow_mut()
                .push(json!([method, path, body]));
            let roles = if self.manager.get() {
                vec!["17"]
            } else {
                vec![]
            };
            self.mock.paused.hold(path).await;
            return Ok(json!({"user":{"id":"11"},"roles":roles}));
        }
        if method == "PATCH" && path == "/webhooks/999/later/messages/@original" {
            self.mock
                .calls
                .borrow_mut()
                .push(json!([method, path, body]));
            return Ok(json!({}));
        }
        let result = self.mock.call(method, path, body).await;
        self.changed.notify_one();
        if method == "POST" && path == "/interactions/715/rejected/callback" {
            return Err(DiscordError::default());
        }
        result
    }

    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

impl Http for Network {
    async fn api(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
        key: Option<&str>,
        timeout: f64,
    ) -> Result<(u16, Value), FetchError> {
        self.mock.api(method, url, body, key, timeout).await
    }

    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        assert_eq!(url, IMAGE);
        assert!(hosts.is_some_and(|hosts| hosts.contains(&"cdn.discordapp.com")));
        let bytes = STANDARD.decode(PNG).unwrap();
        assert!(bytes.len() <= max_bytes);
        self.mock.paused.hold("fetch").await;
        Ok((bytes, "image/png".into()))
    }

    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}

type UploadBot<'a> = Bot<'a, Network, Network>;

fn setup(dir: &Path) -> Result<(App, Network), Box<dyn std::error::Error>> {
    let mut app = App::new()?;
    app.cfg.bot.meme_dir = dir.join("shared").display().to_string();
    app.cfg.bot.server_meme_dir = dir.join("servers").display().to_string();
    app.cfg.engine.typing_min_seconds = 0.;
    app.cfg.engine.typing_max_seconds = 0.;
    let program = env!("CARGO_BIN_EXE_dsbot");
    app.parser = Parser::new(program, "python", ".", Duration::from_secs(30));
    let net = Network {
        mock: app.mock.clone(),
        manager: Rc::new(Cell::new(true)),
        changed: Rc::default(),
    };
    Ok((app, net))
}

fn library(app: &App) -> MemeLibrary {
    MemeLibrary::new(
        &app.cfg.bot.meme_dir,
        &app.cfg.bot.server_meme_dir,
        app.cfg.engine.image_max_bytes,
    )
}

fn upload(iid: u64, token: &str) -> Event {
    let mut cmd = command(iid);
    cmd["token"] = token.into();
    cmd["member"]["permissions"] = "32".into();
    cmd["member"]["roles"] = json!(["17"]);
    cmd["data"] = json!({
        "name":"dsadmin",
        "options":[{"name":"表情包","type":2,"options":[{"name":"上传","type":1,
            "options":[{"name":"图片","type":11,"value":"17"},{"name":"名字","type":3,"value":"色卡"}]}]}],
        "resolved":{"attachments":{"17":{"id":"17","filename":"card.png","size":STANDARD.decode(PNG).unwrap().len(),"url":IMAGE}}}
    });
    event("INTERACTION_CREATE", cmd)
}

async fn paused_upload<'a>(
    app: &'a App,
    net: &Network,
    svc: &'a Services<'a, Network>,
) -> Result<UploadBot<'a>, Box<dyn std::error::Error>> {
    let mut bot = Bot::new(
        Engine::new(&app.db, &app.cfg, Some(77))?.with_roll(|| 1.),
        &app.db,
        &app.cfg,
        svc,
        &app.http,
        net.clone(),
        policy(),
    )?;
    let ready =
        json!({"user":{"id":"999","username":"小D","bot":true},"guilds":[{"id":"1"},{"id":"2"}]});
    bot.event(event("READY", ready), app.at).await?;
    let mut a = guild(1);
    a["owner_id"] = "77".into();
    a["roles"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"17","permissions":"32"}));
    bot.event(event("GUILD_CREATE", a), app.at).await?;
    bot.event(event("GUILD_CREATE", guild(2)), app.at).await?;

    timeout(
        Duration::from_secs(2),
        bot.event(upload(701, "test-callback"), now()),
    )
    .await??;
    app.mock.paused.interrupt("fetch", bot.drain()).await?;
    let acks = app.mock.sent(UPLOAD);
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0]["type"], 5);
    assert_eq!(acks[0]["data"]["flags"], 64);
    Ok(bot)
}

#[tokio::test(flavor = "current_thread")]
async fn a_paused_upload_does_not_block_another_guilds_commands_chat_or_reminders() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;

    let rid = app.db.add_reminder(&Reminder {
        guild_id: 2,
        channel_id: 200,
        ..due(app.at)
    })?;
    let mut status = command(702);
    status["member"]["permissions"] = "32".into();
    status["data"] = json!({"name":"dsadmin","options":[{"type":1,"name":"状态"}]});
    let mut mention = message(703, "<@999> 你好");
    for msg in [&mut status, &mut mention] {
        msg["guild_id"] = "2".into();
        msg["channel_id"] = "200".into();
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    tx.send(event("INTERACTION_CREATE", status)).await?;
    tx.send(event("MESSAGE_CREATE", mention)).await?;
    let completed = async {
        while app.mock.sent(STATUS).is_empty() || app.mock.sent(POSTS).len() < 2 {
            net.changed.notified().await;
        }
    };
    tokio::select! {
        done = bot.run_events(&mut rx) => panic!("事件循环提前退出 {done:?}"),
        result = timeout(Duration::from_secs(5),completed) => result?,
    }
    assert!(!app.mock.paused.replied.get());
    let answer = &app.mock.sent(STATUS)[0]["data"]["content"];
    assert!(answer.as_str().unwrap().contains("今天本频道"));
    let posts = app.mock.sent(POSTS);
    assert!(posts.iter().any(|post| post["content"] == "收到啦"));
    assert!(
        posts
            .iter()
            .any(|post| post["content"].as_str().unwrap().contains("出门"))
    );
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    assert!(library(&app).find(1, "色卡").is_none());

    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(library(&app).find(1, "色卡").is_some());
    assert!(library(&app).find(2, "色卡").is_none());
    let calls = app.mock.calls.borrow();
    assert!(calls.iter().any(|row| row[0] == "GET" && row[1] == MEMBER));
    assert_eq!(calls.iter().filter(|row| row[0] == "PATCH").count(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn same_guild_uploads_are_acknowledged_promptly_and_saved_in_order() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;
    bot.event(upload(704, "later"), now()).await?;
    let later = "/interactions/704/later/callback";
    let acknowledged = async {
        while app.mock.sent(later).is_empty() {
            net.changed.notified().await;
        }
    };
    tokio::select! {
        done = bot.drain() => panic!("第一次上传应仍在等待 {done:?}"),
        result = timeout(Duration::from_secs(2),acknowledged) => result?,
    }
    assert_eq!(app.mock.sent(later)[0]["type"], 5);
    assert!(library(&app).find(1, "色卡").is_none());
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    let calls = app.mock.calls.borrow();
    let edits = calls
        .iter()
        .filter(|row| row[0] == "PATCH")
        .collect::<Vec<_>>();
    assert_eq!(edits.len(), 2);
    for (token, expected) in [("test-callback", "已加入"), ("later", "已经有叫「色卡」")]
    {
        let path = format!("/webhooks/999/{token}/messages/@original");
        let edit = edits.iter().find(|row| row[1] == path).unwrap();
        assert!(edit[2]["content"].as_str().unwrap().contains(expected));
    }
    assert!(library(&app).find(1, "色卡").is_some());
    Ok(())
}

/// 不填名字时用文件原来的名字，不用 Discord 换成的那串乱码。
#[tokio::test(flavor = "current_thread")]
async fn an_unnamed_upload_takes_the_original_file_name() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;
    let mut unnamed = upload(705, "later");
    let data = &mut unnamed.data["data"];
    let options = &mut data["options"][0]["options"][0]["options"];
    options.as_array_mut().unwrap().pop();
    let picture = &mut data["resolved"]["attachments"]["17"];
    picture["filename"] = "3f95c1a15c67fb9f.png".into();
    picture["title"] = "猫猫叹气".into();
    bot.event(unnamed, now()).await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert!(library(&app).find(1, "猫猫叹气").is_some());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn delete_runs_after_the_upload_and_needs_a_successful_ack() -> Test {
    for (iid, token, saved) in [(715, "rejected", true), (716, "later", false)] {
        let tmp = tempfile::tempdir()?;
        let (app, net) = setup(tmp.path())?;
        let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
        let mut bot = paused_upload(&app, &net, &svc).await?;
        // 存得进去，但这里关着发图：要说一声它不会发。
        let guild = dsbot::settings::Scope::Guild(1);
        let off = json!("关");
        bot.engine.settings.set(guild, "images", &off).unwrap();
        let mut delete = upload(iid, token);
        delete.data["data"] = json!({"name":"dsadmin","options":[{
            "name":"表情包","type":2,"options":[{"name":"删除","type":1,
            "options":[{"name":"名字","type":3,"value":"色卡"}]}]
        }]});
        bot.event(delete, now()).await?;
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert_eq!(library(&app).find(1, "色卡").is_some(), saved);
        let calls = app.mock.calls.borrow();
        let responses = calls
            .iter()
            .filter(|row| row[0] == "PATCH")
            .collect::<Vec<_>>();
        let first = responses[0][2]["content"].as_str().unwrap();
        assert!(first.starts_with("已加入这个服务器的表情包库：「色卡」。"));
        assert!(first.contains("⚠️ 但这里关掉了发图，它不会发"));
        if saved {
            assert_eq!(responses.len(), 1);
        } else {
            assert_eq!(responses.len(), 2);
            assert!(
                responses[1][2]["content"]
                    .as_str()
                    .unwrap()
                    .contains("已删除")
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn loss_of_management_rights_or_original_channel_blocks_a_late_upload() -> Test {
    for change in ["member", "channel", "role"] {
        let tmp = tempfile::tempdir()?;
        let (app, net) = setup(tmp.path())?;
        let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
        let mut bot = paused_upload(&app, &net, &svc).await?;
        match change {
            "member" => net.manager.set(false),
            "channel" => {
                bot.event(
                    event(
                        "CHANNEL_DELETE",
                        json!({"id":"100","guild_id":"1","type":0}),
                    ),
                    now(),
                )
                .await?;
            }
            _ => {
                // 成员查询仍会返回原来的角色，提交时应看到角色权限已变更。
                app.mock.paused.release.notify_one();
                app.mock.paused.interrupt(MEMBER, bot.drain()).await?;
                bot.event(
                    event(
                        "GUILD_ROLE_UPDATE",
                        json!({"guild_id":"1","role":{"id":"17","permissions":"0"}}),
                    ),
                    now(),
                )
                .await?;
            }
        }
        app.mock.paused.release.notify_one();
        bot.drain().await?;
        assert!(library(&app).find(1, "色卡").is_none(), "{change}");
        assert!(!app.mock.calls.borrow().iter().any(|row| {
            row[0] == "PATCH"
                && row[2]["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("已加入"))
        }));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_a_download_without_creating_a_file() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;
    timeout(Duration::from_secs(2), bot.shutdown()).await??;
    assert!(!app.mock.paused.replied.get());
    assert!(library(&app).find(1, "色卡").is_none());
    let calls = app.mock.calls.borrow();
    let replies: Vec<_> = calls.iter().filter(|call| call[0] == "PATCH").collect();
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0][2]["content"]
            .as_str()
            .unwrap()
            .contains("已取消")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn waiting_interactions_count_toward_the_guild_limit() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;
    for iid in 710..714 {
        bot.event(upload(iid, "later"), now()).await?;
    }
    let rejected = app.mock.sent("/interactions/713/later/callback");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["type"], 4);
    assert_eq!(rejected[0]["data"]["flags"], 64);
    assert!(
        rejected[0]["data"]["content"]
            .as_str()
            .unwrap()
            .contains("队列已满")
    );
    bot.shutdown().await?;
    assert!(app.mock.sent("/interactions/710/later/callback").is_empty());
    assert!(library(&app).find(1, "色卡").is_none());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_waits_for_an_in_flight_ack_and_closes_both_interactions_once() -> Test {
    let tmp = tempfile::tempdir()?;
    let (app, net) = setup(tmp.path())?;
    let svc = Services::new(&net, &app.cfg, &app.parser, "fake", None);
    let mut bot = paused_upload(&app, &net, &svc).await?;
    bot.event(upload(714, "later"), now()).await?;
    app.mock
        .paused
        .interrupt("/interactions/714/later/callback", bot.drain())
        .await?;
    let shutdown = bot.shutdown();
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    app.mock.paused.release.notify_waiters();
    timeout(Duration::from_secs(2), shutdown).await??;
    let calls = app.mock.calls.borrow();
    for token in ["test-callback", "later"] {
        let path = format!("/webhooks/999/{token}/messages/@original");
        assert_eq!(
            calls
                .iter()
                .filter(|row| row[0] == "PATCH" && row[1] == path)
                .count(),
            1
        );
    }
    assert!(!calls.iter().any(|row| row[1] == MEMBER));
    assert!(library(&app).find(1, "色卡").is_none());
    Ok(())
}
