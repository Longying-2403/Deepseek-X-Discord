//! 在进程内回放网关事件。Discord REST 和模型都使用替身，不加载用户配置或凭据。
use dsbot::{
    config::AppConfig,
    discord::{
        Bot, Restrictions,
        gateway::Event,
        now,
        rest::{Api, DiscordError, Submission},
        sync_commands,
    },
    engine::{Engine, tools::Services},
    files::Parser,
    net::{FetchError, Http, HttpClient},
    store::{Store, reminders::Reminder, sync::SyncError},
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    rc::Rc,
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

type Test = Result<(), Box<dyn std::error::Error>>;
type Client<'a> = Bot<'a, Mock, Mock>;

#[path = "discord_runtime/admin_upload.rs"]
mod admin_upload;
#[path = "discord_runtime/channel_move.rs"]
mod channel_move;
#[path = "discord_runtime/cold_start.rs"]
mod cold_start;
#[path = "discord_runtime/command_membership.rs"]
mod command_membership;
#[path = "discord_runtime/dm_delivery.rs"]
mod dm_delivery;
#[path = "discord_runtime/dm_recent.rs"]
mod dm_recent;
#[path = "discord_runtime/idle_review.rs"]
mod idle_review;
#[path = "discord_runtime/interruptions.rs"]
mod interruptions;
#[path = "discord_runtime/membership.rs"]
mod membership;
#[path = "discord_runtime/music.rs"]
mod music;
#[path = "discord_runtime/named_mentions.rs"]
mod named_mentions;
#[path = "discord_runtime/owner_notes.rs"]
mod owner_notes;
#[path = "discord_runtime/reactions.rs"]
mod reactions;
#[path = "discord_runtime/reconnect.rs"]
mod reconnect;
#[path = "discord_runtime/reminder_home.rs"]
mod reminder_home;
#[path = "discord_runtime/shutdown_usage.rs"]
mod shutdown_usage;
#[path = "panel/support.rs"]
mod support;
#[path = "discord_runtime/waiting.rs"]
mod waiting;

#[tokio::test(flavor = "current_thread")]
async fn deleted_before_first_poll_never_reaches_model_or_ledger() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", message(901, "<@999> 已经撤回")),
        app.at,
    )
    .await?;
    bot.event(
        event(
            "MESSAGE_DELETE",
            json!({"id":"901","channel_id":"100","guild_id":"1"}),
        ),
        app.at + 0.01,
    )
    .await?;
    bot.drain().await?;
    assert!(app.mock.prompts.borrow().is_empty());
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    assert_eq!(
        app.db
            .connection()
            .query_row("SELECT count(*) FROM usage", [], |r| r.get::<_, i64>(0))?,
        0
    );
    // 丢弃旧任务后，同频道下一轮仍应能正常发起。
    bot.event(
        event("MESSAGE_CREATE", message(902, "<@999> 新的一轮")),
        app.at + 1.,
    )
    .await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert!(
        !app.mock.prompts.borrow()[0]
            .to_string()
            .contains("已经撤回")
    );
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn deleted_during_model_call_still_records_the_call_without_new_output() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(
        event("MESSAGE_CREATE", message(903, "<@999> 在途撤回")),
        app.at,
    )
    .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    bot.event(
        event(
            "MESSAGE_DELETE_BULK",
            json!({"ids":["903"],"channel_id":"100","guild_id":"1"}),
        ),
        app.at + 1.,
    )
    .await?;
    app.mock.paused.release.notify_one();
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    assert_eq!(
        app.db
            .connection()
            .query_row("SELECT outcome FROM usage", [], |r| r.get::<_, String>(0))?,
        "discarded"
    );
    assert!(app.db.record_turns(100)?.is_empty());
    Ok(())
}

#[derive(Default, Clone)]
struct Mock {
    calls: Rc<RefCell<Vec<Value>>>,
    prompts: Rc<RefCell<Vec<Value>>>,
    primary: Rc<RefCell<Option<DiscordError>>>,
    /// 查第二个服务器的成员时，先失败这么多次。
    failing: Rc<Cell<u32>>,
    paused: Rc<Pause>,
    answer: Rc<RefCell<Option<Value>>>,
    /// 接下来几次依次这样答，用完才照常回答。
    answers: Rc<RefCell<VecDeque<Value>>>,
    response: Rc<RefCell<Option<(u16, Value)>>>,
    /// 单独查得到的频道，路径到内容。
    rooms: Rc<RefCell<HashMap<String, Value>>>,
    /// 这条路径先按顺序返回这些状态码，用完才照常回答。
    refusals: Rc<RefCell<HashMap<String, VecDeque<u16>>>>,
    /// 和真的客户端一样，查成员一次只办一个，后来的排队。
    lane: Rc<tokio::sync::Mutex<()>>,
    one_by_one: Rc<Cell<bool>>,
}

/// 在替身收到请求后、调用方得到回执前插入停机信号。
#[derive(Default)]
struct Pause {
    path: Cell<Option<&'static str>>,
    entered: Notify,
    release: Notify,
    replied: Cell<bool>,
}

impl Pause {
    async fn hold(&self, path: &str) {
        if self.path.get() == Some(path) {
            self.path.set(None);
            self.entered.notify_one();
            self.release.notified().await;
            self.replied.set(true);
        }
    }
    async fn interrupt(
        &self,
        path: &'static str,
        work: impl Future<Output = rusqlite::Result<()>>,
    ) -> Test {
        self.path.set(Some(path));
        tokio::select! {
            result = work => panic!("未进入预期的在途请求 {result:?}"),
            entered = timeout(Duration::from_secs(5), self.entered.notified()) => entered?,
        }
        Ok(())
    }
    async fn finish(&self, bot: &mut Client<'_>) -> Test {
        let shutdown = bot.shutdown();
        tokio::pin!(shutdown);
        assert!(futures_util::poll!(&mut shutdown).is_pending());
        self.release.notify_one();
        timeout(Duration::from_secs(2), shutdown).await??;
        assert!(self.replied.get());
        Ok(())
    }
}

impl Mock {
    fn refuse(&self, path: &str, statuses: &[u16]) {
        let queue = statuses.iter().copied().collect();
        self.refusals.borrow_mut().insert(path.into(), queue);
    }
    fn sent(&self, path: &str) -> Vec<Value> {
        self.calls
            .borrow()
            .iter()
            .filter(|v| v[0] == "POST" && v[1] == path)
            .map(|v| v[2].clone())
            .collect()
    }
}

impl Api for Mock {
    async fn call_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        if method == "POST" && path == "/channels/900/messages" {
            self.paused.hold("before-message-post").await;
        } else if method == "POST" && path == "/channels/100/messages" {
            self.paused.hold("before-guild-post").await;
        }
        if !valid(Submission::Unsent) {
            return Err(DiscordError::default());
        }
        self.call(method, path, body).await
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.calls.borrow_mut().push(json!([method, path, body]));
        let queued = self.one_by_one.get() && path.contains("/members/");
        let _slot = if queued {
            Some(self.lane.lock().await)
        } else {
            None
        };
        self.paused.hold(path).await;
        let refused = (self.refusals.borrow_mut().get_mut(path)).and_then(VecDeque::pop_front);
        if refused.is_some() {
            return Err(DiscordError {
                status: refused,
                code: None,
            });
        }
        match (method, path) {
            ("POST", "/users/@me/channels") => {
                Ok(json!({"id":"901","type":1,"recipients":[{"id":"11"}]}))
            }
            ("GET", "/guilds/1/members/11") if self.primary.borrow().is_some() => {
                Err(self.primary.borrow().unwrap())
            }
            ("GET", "/guilds/2/members/11") if self.failing.get() > 0 => {
                self.failing.set(self.failing.get() - 1);
                Err(DiscordError {
                    status: Some(503),
                    code: None,
                })
            }
            ("GET", "/guilds/1/members/11" | "/guilds/2/members/11") => {
                Ok(json!({"user":{"id":"11"}}))
            }
            ("POST", path) if path.ends_with("/messages") => {
                Ok(json!({"id":(5000+self.calls.borrow().len()).to_string()}))
            }
            ("POST", path) if path.ends_with("/typing") || path.ends_with("/callback") => {
                Ok(Value::Null)
            }
            ("GET", path) if self.rooms.borrow().contains_key(path) => {
                Ok(self.rooms.borrow()[path].clone())
            }
            ("PUT", path) if path.ends_with("/commands") => Ok(json!([])),
            ("PUT", path) if path.contains("/reactions/") => Ok(Value::Null),
            ("PATCH", "/webhooks/999/test-callback/messages/@original")
            | ("POST", "/webhooks/999/test-callback") => Ok(json!({})),
            _ => panic!("意外的 Discord 调用 {method} {path}"),
        }
    }
    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}
impl Http for Mock {
    async fn api(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        assert_eq!(method, "POST");
        if url.ends_with("/tools/search") {
            // 按歌名找歌。
            let query = body.unwrap()["query"].as_str().unwrap_or_default();
            assert!(query.ends_with(" site:bilibili.com"));
            let hit = json!({"title":"周杰伦《晴天》","url":"https://www.bilibili.com/video/BV1xx411c7mD"});
            return Ok((200, json!({"results":[hit]})));
        }
        assert!(url.ends_with("/chat/completions"));
        self.prompts.borrow_mut().push(body.unwrap().clone());
        self.paused.hold("model").await;
        if let Some(response) = self.response.borrow_mut().take() {
            return Ok(response);
        }
        let answer = self
            .answer
            .borrow_mut()
            .take()
            .or_else(|| self.answers.borrow_mut().pop_front())
            .unwrap_or_else(|| json!({"actions":[{"type":"reply","messages":["收到啦"]}]}));
        Ok((
            200,
            json!({"choices":[{"message":{"content":answer.to_string()}}]}),
        ))
    }
    /// 只有服务器表情的图会在这里下载，都当成已经删掉了。
    async fn fetch(
        &self,
        url: &str,
        _: usize,
        _: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        assert!(url.starts_with("https://cdn.discordapp.com/emojis/"));
        Err(FetchError {
            status: Some(404),
            ..Default::default()
        })
    }
    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}

fn policy() -> Restrictions {
    Restrictions {
        application: 999,
        owner: 77,
        controls: vec![1, 3],
        guilds: vec![1, 2],
        channels: vec![100, 200],
        direct_messages: true,
    }
}
fn event(kind: &str, data: Value) -> Event {
    Event {
        kind: kind.to_owned(),
        data,
    }
}
fn guild(gid: u64) -> Value {
    json!({"id":gid.to_string(),"name":format!("测试服 {gid}"),
        "roles":[{"id":gid.to_string(),"permissions":"1024"}],
        "members":[{"user":{"id":"999","bot":true},"nick":"小D","roles":[]}],
        "channels":[{"id":(100*gid).to_string(),"type":0,"name":"茶室","permission_overwrites":[]},
            {"id":(100*gid+1).to_string(),"type":0,"name":"不在白名单","permission_overwrites":[]}]})
}
fn message(mid: u64, text: &str) -> Value {
    json!({"id":mid.to_string(),"channel_id":"100","guild_id":"1","type":0,
        "author":{"id":"11","username":"小明"},"content":text,
        "mentions":[{"id":"999","username":"小D","bot":true}]})
}
fn dm(mid: u64) -> Value {
    let mut m = message(mid, "私信问题");
    m["channel_id"] = "900".into();
    m["guild_id"] = Value::Null;
    m["mentions"] = json!([]);
    m
}
/// 小明在频道里的一次操作。不另外写做什么的话，是在 /ds 面板上把更新公告关掉。
fn command(id: u64) -> Value {
    json!({"id":id.to_string(),"guild_id":"1","channel_id":"100","application_id":"999","token":"test-callback",
        "member":{"user":{"id":"11","username":"小明"},"permissions":"0"},"type":3,
        "data":support::press("p8me:news:off")})
}
/// 「清空私信记录」问过以后点「确认清空」。
fn wipe(at: f64) -> Value {
    support::press(&format!("p8me:wipe-sure:{}", at as u64 + 60))
}

struct App {
    db: Store,
    cfg: AppConfig,
    parser: Parser,
    mock: Mock,
    http: HttpClient,
    at: f64,
}
impl App {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        // 打字的停顿另有测试，这里不真的等。
        let mut cfg = AppConfig::default();
        cfg.engine.typing_min_seconds = 0.;
        cfg.engine.typing_max_seconds = 0.;
        Ok(Self {
            db: Store::in_memory()?,
            cfg,
            parser: Parser::default(),
            mock: Mock::default(),
            http: HttpClient::new()?,
            at: now() - 15.,
        })
    }
    fn services(&self) -> Services<'_, Mock> {
        Services::new(&self.mock, &self.cfg, &self.parser, "fake", None)
    }
    async fn online<'a>(
        &'a self,
        svc: &'a Services<'a, Mock>,
        r: Restrictions,
    ) -> rusqlite::Result<Client<'a>> {
        let engine = Engine::new(&self.db, &self.cfg, Some(77))?.with_roll(|| 1.);
        let mut bot = Bot::new(
            engine,
            &self.db,
            &self.cfg,
            svc,
            &self.http,
            self.mock.clone(),
            r,
        )?;
        let ready = json!({"user":{"id":"999","username":"小D","bot":true},"application":{"id":"999"},
                        "guilds":[{"id":"1"},{"id":"2"},{"id":"3"}]});
        bot.event(event("READY", ready), self.at).await?;
        for gid in 1..=3 {
            bot.event(event("GUILD_CREATE", guild(gid)), self.at)
                .await?;
        }
        Ok(bot)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn mention_roundtrip_deduplicates_gateway_replay_and_ignores_self() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let first = message(501, "<@999> 说句话");
    for _ in 0..2 {
        bot.event(event("MESSAGE_CREATE", first.clone()), app.at)
            .await?;
    }
    bot.drain().await?;
    let out = app.mock.sent("/channels/100/messages");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["content"], "收到啦");
    assert_eq!(out[0]["message_reference"]["message_id"], "501");
    assert_eq!(out[0]["allowed_mentions"]["parse"], json!([]));
    assert_eq!(out[0]["allowed_mentions"]["replied_user"], true);
    assert!(
        app.mock.prompts.borrow()[0]["messages"]
            .to_string()
            .contains("说句话")
    );
    assert_eq!(app.db.record_turns(100)?.len(), 2);
    let mut echo = message(502, "收到啦");
    echo["author"] = json!({"id":"999","bot":true});
    bot.event(event("MESSAGE_CREATE", echo), app.at + 1.)
        .await?;
    bot.event(event("MESSAGE_CREATE", first), app.at + 2.)
        .await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    assert!(bot.engine.pending(100).is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn partial_edit_invalidates_old_answer_and_bulk_deletion_clears_pending_and_history() -> Test
{
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(501, "早先的说法")), app.at)
        .await?;
    let patch = json!({"channel_id":"100","guild_id":"1","id":"501","edited_timestamp":"2026-10-07T00:00:00Z","content":"修订的说法"});
    bot.event(event("MESSAGE_UPDATE", patch), app.at + 1.)
        .await?;
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    let turns = app.db.record_turns(100)?;
    assert_eq!(turns.len(), 2);
    let text = turns[0].content.to_string();
    assert!(text.contains("修订的说法") && !text.contains("早先的说法"));
    bot.event(event("MESSAGE_CREATE", message(502, "马上删除")), now())
        .await?;
    let deleted = json!({"channel_id":"100","guild_id":"1","ids":["501","502","999999"]});
    bot.event(event("MESSAGE_DELETE_BULK", deleted), now())
        .await?;
    bot.drain().await?;
    assert!(bot.engine.pending(100).is_empty());
    assert!(
        app.db
            .record_turns(100)?
            .iter()
            .all(|t| !t.content.to_string().contains("修订的说法"))
    );
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn channel_and_role_updates_invalidate_in_flight_shared_chat() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let key = bot.engine.link_channels(100, 200, app.at)?;
    bot.event(
        event("MESSAGE_CREATE", message(501, "不再允许分享")),
        app.at,
    )
    .await?;
    let hide = json!({"guild_id":"1","id":"100","permission_overwrites":[{"id":"1","type":0,"deny":"1024","allow":"0"}]});
    bot.event(event("CHANNEL_UPDATE", hide), app.at + 1.)
        .await?;
    assert!(matches!(
        bot.engine.link_channels(100, 200, now()),
        Err(SyncError::Unavailable)
    ));
    bot.drain().await?;
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    assert!(app.db.record_turns(key)?.is_empty());
    let restore = json!({"guild_id":"1","id":"100","permission_overwrites":[]});
    bot.event(event("CHANNEL_UPDATE", restore), now()).await?;
    for (permission, public) in [("0", false), ("1024", true)] {
        let change = json!({"guild_id":"2","role":{"id":"2","permissions":permission}});
        bot.event(event("GUILD_ROLE_UPDATE", change), now()).await?;
        let link = bot.engine.link_channels(100, 200, now());
        assert!(matches!(
            (link, public),
            (Err(SyncError::AlreadyLinked), true) | (Err(SyncError::Unavailable), false)
        ));
    }
    bot.event(
        event("CHANNEL_DELETE", json!({"guild_id":"2","id":"200"})),
        now(),
    )
    .await?;
    assert!(matches!(
        bot.engine.link_channels(100, 200, now()),
        Err(SyncError::Unavailable)
    ));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn restricted_guild_channel_and_private_routes_do_not_call_any_service() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app
        .online(
            &svc,
            Restrictions {
                direct_messages: false,
                ..policy()
            },
        )
        .await?;
    assert!(matches!(
        bot.engine.link_channels(100, 300, now()),
        Err(SyncError::Unavailable)
    ));
    for (id, gid, cid) in [(501, 1, 101), (502, 3, 300), (503, 2, 100)] {
        let mut m = message(id, "禁止读取");
        m["guild_id"] = json!(gid);
        m["channel_id"] = json!(cid);
        bot.event(event("MESSAGE_CREATE", m), app.at).await?;
    }
    bot.event(event("MESSAGE_CREATE", dm(504)), app.at).await?;
    let mut cmd = command(601);
    cmd["channel_id"] = "101".into();
    bot.event(event("INTERACTION_CREATE", cmd), app.at).await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    assert!(!app.db.announce_off(11)?);
    assert!(app.db.dm_home(11)?.is_none());
    assert!(app.mock.calls.borrow().is_empty());
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_panel_is_private_and_a_repeated_click_counts_once() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let mut other = command(601);
    other["application_id"] = "888".into();
    bot.event(event("INTERACTION_CREATE", other), app.at)
        .await?;
    assert!(!app.db.announce_off(11)?);
    let mut open = command(603);
    open["type"] = 2.into();
    open["data"] = json!({"name":"ds"});
    for ask in [open, command(602), command(602)] {
        bot.event(event("INTERACTION_CREATE", ask), app.at).await?;
    }
    assert!(app.db.announce_off(11)?);
    // 打开的面板只有他看得到，点了以后换掉的还是那一条。
    for (iid, kind) in [(603, 4), (602, 7)] {
        let path = format!("/interactions/{iid}/test-callback/callback");
        let out = app.mock.sent(&path);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["type"], kind);
        support::check(&out[0]);
    }
    assert!(
        app.mock
            .sent("/interactions/601/test-callback/callback")
            .is_empty()
    );
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn temporary_member_lookup_failure_never_changes_home_or_erases_private_history() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "旧服备注", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    for (n, (status, code)) in [
        (None, None),
        (Some(403), Some(50013)),
        (Some(404), Some(10004)),
        (Some(404), None),
        (Some(503), None),
    ]
    .into_iter()
    .enumerate()
    {
        *app.mock.primary.borrow_mut() = Some(DiscordError { status, code });
        bot.event(
            event("MESSAGE_CREATE", dm(501 + n as u64)),
            app.at + n as f64,
        )
        .await?;
    }
    bot.tick(now()).await?;
    bot.drain().await?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    assert_eq!(app.db.channel_notes(900)?[0].1, "旧服备注");
    assert!(bot.engine.pending(900).is_empty());
    assert!(
        app.mock
            .calls
            .borrow()
            .iter()
            .all(|v| v[1] == "/guilds/1/members/11")
    );
    // 后面几条跟着第一条一起等，不逐条去问。
    assert_eq!(app.mock.calls.borrow().len(), 2);
    assert!(app.mock.prompts.borrow().is_empty());

    // 查得到了：先前那几条都没丢，一次答完。
    *app.mock.primary.borrow_mut() = None;
    bot.tick(now() + 30.).await?;
    bot.tick(now() + 45.).await?;
    bot.drain().await?;
    let prompts = app.mock.prompts.borrow();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].to_string().contains("#5"));
    assert_eq!(app.mock.sent("/channels/900/messages").len(), 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn confirmed_departure_switches_only_after_finding_another_shared_guild() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.add_channel_note(900, "旧服备注", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(404),
        code: Some(10007),
    });
    bot.event(event("MESSAGE_CREATE", dm(510)), app.at).await?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert!(app.db.channel_notes(900)?.is_empty());
    assert_eq!(bot.engine.pending(900)[0].guild_id, 2);
    let notices = app.mock.sent("/channels/900/messages");
    assert_eq!(notices.len(), 1);
    assert!(notices[0]["content"].as_str().unwrap().contains("测试服 2"));
    assert!(!notices[0].to_string().contains("旧服备注"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn direct_message_waits_for_typing_then_sends_without_a_quote() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    app.db.set_dm_prompt(11, 1, "独立私信偏好")?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(501)), app.at).await?;
    bot.event(
        event("TYPING_START", json!({"channel_id":"900","user_id":"11"})),
        app.at + 2.,
    )
    .await?;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    assert!(app.mock.prompts.borrow().is_empty());
    bot.tick(app.at + 9.).await?;
    bot.drain().await?;
    let out = app.mock.sent("/channels/900/messages");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["content"], "收到啦");
    assert!(out[0].get("message_reference").is_none());
    assert_eq!(out[0]["allowed_mentions"]["replied_user"], false);
    assert!(
        app.mock.prompts.borrow()[0]["messages"]
            .to_string()
            .contains("独立私信偏好")
    );
    assert_eq!(app.db.record_guild(900)?, Some(1));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn sync_never_exposes_owner_commands_globally_or_outside_allowed_guilds() -> Test {
    let mock = Mock::default();
    sync_commands(&mock, &policy()).await?;
    let calls = mock.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0][1], "/applications/999/commands");
    assert!(!calls[0][2].to_string().contains("dsowner"));
    assert_eq!(calls[1][1], "/applications/999/guilds/1/commands");
    assert_eq!(calls[1][2][0]["name"], "dsowner");
    Ok(())
}

fn due(at: f64) -> Reminder {
    Reminder {
        id: 0,
        owner_id: 11,
        owner_name: "小明".into(),
        guild_id: 1,
        channel_id: 100,
        dm: false,
        private: false,
        targets: vec![(11, "小明".into())],
        text: "出门".into(),
        say: None,
        due_at: at + 1.,
        created_at: at,
        status: "set".into(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_finishes_inflight_reminder_and_never_starts_queued_work() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let id = app.db.add_reminder(&due(app.at))?;
    bot.tick(now()).await?;
    app.mock
        .paused
        .interrupt("/channels/100/messages", bot.drain())
        .await?;
    assert_eq!(app.db.reminder(id)?.unwrap().status, "sending");
    let later = app.db.add_reminder(&due(app.at))?;
    bot.tick(now()).await?;
    bot.event(event("MESSAGE_CREATE", message(802, "<@999> 排队")), app.at)
        .await?;
    app.mock.paused.finish(&mut bot).await?;
    bot.event(
        event("MESSAGE_CREATE", message(803, "<@999> 关停后")),
        now(),
    )
    .await?;
    bot.tick(now()).await?;
    bot.shutdown().await?;
    assert_eq!(app.db.reminder(id)?.unwrap().status, "done");
    assert_eq!(app.db.reminder(later)?.unwrap().status, "set");
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_timeout_marks_unacknowledged_reminder_uncertain_and_never_retries() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let id = app.db.add_reminder(&due(app.at))?;
    bot.tick(now()).await?;
    app.mock
        .paused
        .interrupt("/channels/100/messages", bot.drain())
        .await?;
    {
        let shutdown = bot.shutdown();
        tokio::pin!(shutdown);
        assert!(futures_util::poll!(&mut shutdown).is_pending());
    }
    drop(bot);
    assert_eq!(app.db.reminder(id)?.unwrap().status, "uncertain");
    let mut restarted = app.online(&svc, policy()).await?;
    restarted.tick(now()).await?;
    restarted.drain().await?;
    assert_eq!(app.mock.sent("/channels/100/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_keeps_callback_alive_after_event_loop_cancelled() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let path = "/interactions/800/test-callback/callback";
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    tx.try_send(event("INTERACTION_CREATE", command(800)))
        .unwrap();
    tx.try_send(event("INTERACTION_CREATE", command(801)))
        .unwrap();
    app.mock
        .paused
        .interrupt(path, bot.run_events(&mut rx))
        .await?;
    app.mock.paused.finish(&mut bot).await?;
    assert!(app.db.announce_off(11)?);
    assert_eq!(app.mock.sent(path).len(), 1);
    assert_eq!(rx.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_skips_later_segments_of_a_reply() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    *app.mock.answer.borrow_mut() =
        Some(json!({"actions":[{"type":"reply","messages":["第一条","第二条"]}]}));
    bot.event(
        event("MESSAGE_CREATE", message(900, "<@999> 分两条")),
        app.at,
    )
    .await?;
    let path = "/channels/100/messages";
    app.mock.paused.interrupt(path, bot.drain()).await?;
    app.mock.paused.finish(&mut bot).await?;
    assert_eq!(app.mock.sent(path).len(), 1);
    assert_eq!(app.mock.sent(path)[0]["content"], "第一条");
    assert_eq!(app.mock.prompts.borrow().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_pending_model_request_without_waiting_for_a_reply() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", message(900, "<@999> 在吗")), app.at)
        .await?;
    app.mock.paused.interrupt("model", bot.drain()).await?;
    timeout(Duration::from_secs(2), bot.shutdown()).await??;
    assert!(!app.mock.paused.replied.get());
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn due_reminders_stay_in_scope_and_are_sent_once_even_if_ticks_overlap() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    let reminder = due(app.at);
    let allowed = app.db.add_reminder(&reminder)?;
    let blocked = app.db.add_reminder(&Reminder {
        channel_id: 101,
        ..reminder.clone()
    })?;
    bot.tick(app.at).await?;
    bot.drain().await?;
    assert!(app.mock.calls.borrow().is_empty());
    bot.tick(app.at + 2.).await?;
    bot.tick(app.at + 3.).await?;
    bot.drain().await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    let out = app.mock.sent("/channels/100/messages");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["allowed_mentions"]["users"], json!(["11"]));
    assert!(out[0]["content"].as_str().unwrap().contains("出门"));
    assert!(app.mock.sent("/channels/101/messages").is_empty());
    assert_eq!(app.db.reminder(allowed)?.unwrap().status, "done");
    assert_eq!(app.db.reminder(blocked)?.unwrap().status, "set");
    drop(bot);
    // 遇到私信记录与实际群聊频道冲突，或私信频道已属于其他人，禁止投递。
    app.db.set_dm_home(11, 1, Some(101))?;
    app.db.set_dm_home(12, 1, Some(900))?;
    for cid in [101, 900] {
        app.db.add_reminder(&Reminder {
            private: true,
            dm: true,
            channel_id: cid,
            ..reminder.clone()
        })?;
    }
    let mut bot = app.online(&svc, policy()).await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    for cid in [101, 900] {
        assert!(
            app.mock
                .sent(&format!("/channels/{cid}/messages"))
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn private_reminder_requires_live_membership_even_with_cached_chat() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.mark_dm_noticed(11, "dm_memory", app.at)?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("MESSAGE_CREATE", dm(555)), app.at).await?;
    let rid = app.db.add_reminder(&Reminder {
        id: 0,
        owner_id: 11,
        owner_name: "小明".into(),
        guild_id: 1,
        channel_id: 900,
        dm: true,
        private: true,
        targets: vec![(11, "小明".into())],
        text: "保密提醒".into(),
        say: None,
        due_at: app.at + 1.,
        created_at: app.at,
        status: "set".into(),
    })?;
    *app.mock.primary.borrow_mut() = Some(DiscordError {
        status: Some(404),
        code: Some(10007),
    });
    bot.tick(app.at + 2.).await?;
    bot.drain().await?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    bot.event(event("DISCONNECTED", Value::Null), app.at + 3.)
        .await?;
    bot.event(event("RESUMED", Value::Null), app.at + 9.)
        .await?;
    bot.tick(app.at + 10.).await?;
    bot.drain().await?;
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    *app.mock.primary.borrow_mut() = None;
    bot.tick(app.at + 11.).await?;
    bot.drain().await?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "done");
    assert_eq!(app.mock.sent("/channels/900/messages").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn resume_replays_messages_in_order_and_answers_only_after_resumed() -> Test {
    let app = App::new()?;
    let svc = app.services();
    let mut bot = app.online(&svc, policy()).await?;
    bot.event(event("DISCONNECTED", Value::Null), app.at)
        .await?;
    let mut prior = message(510, "恢复前的上一句");
    prior["mentions"] = json!([]);
    let call = message(511, "<@999> 恢复前的下一句");
    for item in [prior, call.clone(), call.clone()] {
        bot.event(event("MESSAGE_CREATE", item), app.at + 1.)
            .await?;
    }
    bot.tick(app.at + 2.).await?;
    bot.drain().await?;
    assert!(app.mock.calls.borrow().is_empty());
    assert!(app.mock.prompts.borrow().is_empty());
    bot.event(event("RESUMED", json!({})), app.at + 3.).await?;
    bot.tick(app.at + 4.).await?;
    bot.drain().await?;
    bot.event(event("MESSAGE_CREATE", call), now()).await?;
    bot.tick(now()).await?;
    bot.drain().await?;
    let asks = app.mock.prompts.borrow();
    assert_eq!(asks.len(), 1);
    let messages = asks[0]["messages"].to_string();
    assert!(messages.find("恢复前的上一句").unwrap() < messages.find("恢复前的下一句").unwrap());
    assert_eq!(messages.matches("恢复前的下一句").count(), 1);
    let posted = app.mock.sent("/channels/100/messages");
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["message_reference"]["message_id"], "511");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn owner_announcement_requires_confirmation_and_restricts_delivery_to_enabled_targets() -> Test
{
    let app = App::new()?;
    app.db.set_announce_channel(1, Some(100))?;
    app.db.set_announce_channel(2, Some(201))?;
    app.db.set_dm_home(11, 1, Some(900))?;
    let svc = app.services();
    let mut bot = app
        .online(
            &svc,
            Restrictions {
                direct_messages: false,
                ..policy()
            },
        )
        .await?;
    let action = |id, kind, uid, data: Value| {
        let mut i = command(id);
        i["member"]["user"]["id"] = json!(uid);
        i["type"] = json!(kind);
        i["data"] = data;
        event("INTERACTION_CREATE", i)
    };
    let response = |id: u64| {
        app.mock
            .sent(&format!("/interactions/{id}/test-callback/callback"))[0]
            .clone()
    };
    // 从面板上一路点过来：发公告、都发、写好、确认。
    let open = support::press("p8owner:all:news");
    bot.event(action(609, 3, 77, open), app.at).await?;
    let page = response(609);
    support::check(&page);
    let all = support::button(&page, "都发")["custom_id"]
        .as_str()
        .unwrap();
    bot.event(action(610, 3, 77, support::press(all)), app.at)
        .await?;
    let modal = response(610);
    assert_eq!(modal["type"], 9);
    support::check(&modal);
    let compose = support::fill(&modal, &["测试公告", "请勿提醒 @everyone"]);
    bot.event(action(611, 5, 77, compose), app.at + 1.).await?;
    let preview = response(611);
    support::check(&preview);
    assert_eq!(preview["type"], 7);
    let text = support::text(&preview);
    assert!(text.contains("<#100>") && !text.contains("<#201>"));
    assert!(text.contains("请勿提醒"));
    let send = support::button(&preview, "确认发送")["custom_id"].as_str();
    let send = support::press(send.unwrap());
    bot.event(action(612, 3, 11, send.clone()), app.at + 2.)
        .await?;
    bot.drain().await?;
    assert!(app.mock.sent("/channels/100/messages").is_empty());
    bot.event(action(613, 3, 77, send.clone()), app.at + 3.)
        .await?;
    bot.drain().await?;
    // 办完以后写在同一个面板上，回到面板的按钮还在。
    let result = app
        .mock
        .calls
        .borrow()
        .iter()
        .rfind(|c| c[0] == "PATCH")
        .unwrap()[2]
        .clone();
    let result = json!({"type":7,"data":result});
    support::check(&result);
    support::button(&result, "‹ 返回");
    bot.event(action(614, 3, 77, send), app.at + 4.).await?;
    bot.drain().await?;
    let out = app.mock.sent("/channels/100/messages");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["allowed_mentions"]["parse"], json!([]));
    assert!(app.mock.sent("/channels/201/messages").is_empty());
    assert!(app.mock.sent("/channels/900/messages").is_empty());
    assert!(app.mock.prompts.borrow().is_empty());
    Ok(())
}
