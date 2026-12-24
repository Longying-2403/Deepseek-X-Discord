//! 公告只向内存替身提交，不读取任何真实用户、配置凭据或聊天记录。
use dsbot::{
    config::AppConfig,
    discord::{
        announce::{Plan, compose, default_title, draft},
        delivery::allowed_mentions,
        rest::{Api, DiscordError},
    },
    engine::Engine,
    models::ChannelPlace,
    settings::Scope,
    store::Store,
};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const DAY: f64 = 86400.;

#[derive(Clone, Default)]
struct Mock<'a> {
    requests: Rc<RefCell<Vec<Value>>>,
    decline_while_opening: Option<&'a Store>,
    block: Option<u64>,
    member_error: Option<DiscordError>,
}

impl Api for Mock<'_> {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.requests.borrow_mut().push(json!([path, body]));
        if method == "GET" {
            assert_eq!(path, "/guilds/1/members/11");
            if let Some(err) = self.member_error {
                return Err(err);
            }
            return Ok(json!({"user":{"id":"11"}}));
        }
        assert_eq!(method, "POST");
        if path == "/users/@me/channels" {
            let uid = body.unwrap()["recipient_id"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap();
            if let Some(db) = self.decline_while_opening {
                db.set_announce_off(uid, true).unwrap()
            }
            return Ok(
                json!({"id":(5000+uid).to_string(),"type":1,"recipients":[{"id":uid.to_string()}]}),
            );
        }
        if self
            .block
            .is_some_and(|n| path == format!("/channels/{n}/messages"))
        {
            return Err(DiscordError {
                status: Some(403),
                code: Some(50013),
            });
        }
        Ok(json!({"id":"124"}))
    }
    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

fn guilds() -> BTreeMap<u64, Value> {
    BTreeMap::from([
        (1, json!({"name":"甲服","channels":[{"id":"150","type":0}]})),
        (2, json!({"name":"乙服","channels":[{"id":"250","type":5}]})),
        (3, json!({"name":"丙服"})),
        (4, json!({"name":"丁服","unavailable":true})),
    ])
}
fn place(engine: &mut Engine<'_>, db: &Store, guild: i64, channel: i64) -> Test {
    db.set_announce_channel(guild, Some(channel))?;
    engine.set_place(
        channel as u64,
        ChannelPlace {
            guild_id: guild as u64,
            name: "公告".to_owned(),
            public: true,
            ..Default::default()
        },
        "测试",
    )?;
    Ok(())
}
fn person(db: &Store, user: i64, guild: i64, days: f64) -> Test {
    db.set_dm_home(user, guild, Some(5000 + user))?;
    db.connection().execute(
        "UPDATE dm_homes SET updated_at=? WHERE user_id=?",
        rusqlite::params![T - days * DAY, user],
    )?;
    Ok(())
}

#[test]
fn release_drafts_follow_the_python_version_and_respect_scope() {
    let version = include_str!("../../dsbot/__init__.py")
        .lines()
        .find_map(|line| line.strip_prefix("__version__ = "))
        .unwrap()
        .trim_matches('"');
    assert_eq!(default_title(), format!("更新公告 · v{version}"));
    let notes = include_str!("../../dsbot/whatsnew.py")
        .split(&format!("\"{version}\": ["))
        .nth(1)
        .unwrap()
        .split("],")
        .next()
        .unwrap()
        .lines()
        .map(str::trim)
        .collect::<String>()
        .replace("\"\"", "");
    for item in draft("all").lines() {
        assert!(notes.contains(item.trim_start_matches("- ")));
    }
    assert!(draft("server").contains("主动读链接"));
    assert!(!draft("dm").contains("主动读链接"));
    assert!(draft("dm").contains("个人提示词"));
    assert_eq!(
        compose(" 标题\n换行 ", " 正文 ", false),
        "📢 **标题 换行**\n正文"
    );
    let text = compose(&"名".repeat(500), &"文".repeat(5000), true);
    assert!(text.ends_with("`/ds-dm 更新公告 值:关`"));
    assert!(text.chars().count() <= 2000);
    assert_eq!(text.matches('名').count(), 80);
    assert_eq!(text.matches('文').count(), 1700);
}

#[test]
fn planning_limits_delivery_to_current_guilds_and_recent_consents() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    place(&mut engine, &db, 1, 150)?;
    db.set_announce_channel(2, Some(150))?;
    db.set_announce_channel(4, Some(450))?;
    db.set_announce_channel(9, Some(950))?;
    for (uid, guild, days) in [
        (91721, 1, 30.),
        (22222, 1, 30.1),
        (33333, 1, 1.),
        (44444, 4, 2.),
        (55555, 8, 0.),
        (66666, 2, 4.),
    ] {
        person(&db, uid, guild, days)?;
    }
    db.set_announce_off(33333, true)?;
    db.set_dm_home(77777, 1, None)?;
    engine.settings.set(Scope::Guild(2), "dm", &json!(false))?;
    let plan = Plan::new("all", &db, &engine, &guilds(), T)?;
    let preview = plan.preview();
    assert!(preview.contains("甲服") && preview.contains("<#150>"));
    assert!(preview.contains("失效") && preview.contains("乙服") && preview.contains("丙服"));
    assert!(!preview.contains("丁服") && !preview.contains("91721"));
    assert!(
        preview.contains("私信 1 人")
            && preview.contains("1 人拒收")
            && preview.contains("1 人超过")
            && preview.contains("3 人的私信")
    );
    assert!(Plan::new("unknown", &db, &engine, &guilds(), T).is_err());
    let mut deleted = guilds();
    deleted.get_mut(&1).unwrap()["channels"] = json!([]);
    assert!(Plan::new("server", &db, &engine, &deleted, T)?.empty());
    let mut limited = plan.clone();
    limited.restrict(&[199], false);
    assert!(limited.empty());
    let mut limited = plan.clone();
    limited.restrict(&[], false);
    assert!(!limited.empty() && limited.preview().contains("私信 0 人"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn restricted_batch_sends_once_per_destination_no_pings_and_logs_counts() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    place(&mut engine, &db, 1, 150)?;
    place(&mut engine, &db, 2, 250)?;
    person(&db, 11, 1, 2.)?;
    let mut plan = Plan::new("all", &db, &engine, &guilds(), T)?;
    plan.restrict(&[150], true);
    let api = Mock::default();
    let result = plan
        .send(" 标题 ", " @everyone <@11> ", &db, &api, T)
        .await?;
    assert!(result.contains("1 个公告频道") && result.contains("私信发出去 1 人"));
    let calls = api.requests.borrow();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0][0], "/channels/150/messages");
    assert_eq!(calls[1][0], "/guilds/1/members/11");
    assert_eq!(calls[3][0], "/channels/5011/messages");
    for idx in [0, 3] {
        assert_eq!(
            calls[idx][1]["allowed_mentions"],
            allowed_mentions(false, &[])
        );
        let payload = calls[idx][1]["content"].as_str().unwrap();
        assert_eq!(payload.contains("值:关"), idx == 3);
    }
    assert_eq!(db.channel_notes(150)?.len(), 1);
    assert_eq!(db.channel_notes(5011)?.len(), 1);
    assert!(db.channel_notes(250)?.is_empty());
    let counts: (usize, usize, usize) = db.connection().query_row(
        "SELECT channels,dms,failed FROM announcements WHERE title='标题'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(counts, (1, 1, 0));
    Ok(())
}

#[test]
fn long_server_lists_preserve_counts_and_dm_summary() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    let mut guilds = BTreeMap::new();
    for id in 1..=60 {
        guilds.insert(
            id as u64,
            json!({"name":"🏡".repeat(80),"channels":[{"id":id+100,"type":0}]}),
        );
        if id <= 20 {
            place(&mut engine, &db, id, id + 100)?;
        } else if id <= 40 {
            db.set_announce_channel(id, Some(id + 100))?;
        }
    }
    person(&db, 11, 1, 0.)?;
    let preview = Plan::new("all", &db, &engine, &guilds, T)?.preview();
    assert!(preview.encode_utf16().count() < 1400);
    assert!(preview.contains("20 个公告频道") && preview.contains("<#101>"));
    assert_eq!(preview.matches("另有").count(), 3);
    assert!(preview.contains("私信 1 人"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn changed_scope_after_preview_or_while_opening_dm_never_posts() -> Test {
    for mode in 0..5 {
        let db = Store::in_memory()?;
        let cfg = AppConfig::default();
        let mut engine = Engine::new(&db, &cfg, None)?;
        place(&mut engine, &db, 1, 150)?;
        person(&db, 11, 1, 2.)?;
        let plan = Plan::new("all", &db, &engine, &guilds(), T)?;
        db.set_announce_channel(1, Some(250))?;
        let mut api = Mock::default();
        match mode {
            0 => db.set_announce_off(11, true)?,
            1 => db.set_dm_home(11, 2, Some(5011))?,
            2 => {
                engine.settings.set(Scope::Guild(1), "dm", &json!(false))?;
            }
            3 => {
                engine.settings.set(Scope::Global, "dm", &json!(false))?;
            }
            _ => api.decline_while_opening = Some(&db),
        }
        plan.send("题", "正文", &db, &api, T).await?;
        assert_eq!(api.requests.borrow().len(), 2 * usize::from(mode == 4));
        assert!(db.channel_notes(5011)?.is_empty() && db.channel_notes(150)?.is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn announcement_never_opens_dm_if_membership_was_lost_or_uncertain() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let engine = Engine::new(&db, &cfg, None)?;
    person(&db, 11, 1, 1.)?;
    let plan = Plan::new("dm", &db, &engine, &guilds(), T)?;
    for (status, code) in [(404, Some(10007)), (503, None)] {
        let api = Mock {
            member_error: Some(DiscordError {
                status: Some(status),
                code,
            }),
            ..Default::default()
        };
        let result = plan.send("公告", "内容", &db, &api, T).await?;
        assert!(result.contains("跳过 1 个目标"));
        assert_eq!(api.requests.borrow().len(), 1);
        assert_eq!(api.requests.borrow()[0][0], "/guilds/1/members/11");
        assert!(db.channel_notes(5011)?.is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn failed_channel_does_not_block_later_messages_or_create_notes() -> Test {
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let mut engine = Engine::new(&db, &cfg, None)?;
    place(&mut engine, &db, 1, 150)?;
    place(&mut engine, &db, 2, 250)?;
    let plan = Plan::new("server", &db, &engine, &guilds(), T)?;
    let api = Mock {
        block: Some(150),
        ..Default::default()
    };
    let result = plan.send("公告", "内容", &db, &api, T).await?;
    assert!(result.contains("<#150>"));
    assert_eq!(api.requests.borrow().len(), 2);
    assert!(db.channel_notes(150)?.is_empty());
    assert_eq!(db.channel_notes(250)?.len(), 1);
    Ok(())
}
