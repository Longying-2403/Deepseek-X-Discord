//! 离线验证生产范围和独立测试白名单。仅回放网关事件，不发起模型请求。
use dsbot::{
    config::AppConfig,
    discord::{
        Bot, Restrictions,
        gateway::Event,
        now, production,
        rest::{Api, DiscordError},
        sync_commands,
    },
    engine::{Engine, tools::Services},
    files::Parser,
    net::HttpClient,
    settings::Scope,
    store::Store,
};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

type Test = Result<(), Box<dyn std::error::Error>>;
type Call = (String, Option<Value>);

#[derive(Default, Clone)]
struct Fake {
    calls: Rc<RefCell<Vec<Call>>>,
    full_page: bool,
    stale: bool,
}

impl Api for Fake {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.calls.borrow_mut().push((path.to_owned(), body));
        match (method, path) {
            ("GET", "/users/@me") => Ok(json!({"id":"999","bot":true})),
            ("GET", "/users/@me/guilds?limit=200&after=0") if self.full_page => Ok(Value::Array(
                (1..=200).rev().map(|id| json!({"id":id})).collect(),
            )),
            ("GET", "/users/@me/guilds?limit=200&after=0") => Ok(json!([{"id":1}])),
            ("GET", "/users/@me/guilds?limit=200&after=200") => {
                Ok(json!([{"id":if self.stale { 200 } else { 201 }}]))
            }
            ("PUT", p) if p.ends_with("/commands") => Ok(json!([])),
            ("POST", p) if p.ends_with("/callback") => Ok(Value::Null),
            _ => panic!("意外的请求 {method} {path}"),
        }
    }

    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn startup_authenticates_and_syncs_only_joined_controls_across_pages() -> Test {
    let mut api = Fake {
        full_page: true,
        ..Default::default()
    };
    assert!(production(&api, Some(998), 77, &[1]).await.is_err());
    assert_eq!(api.calls.borrow().len(), 1);
    api.stale = true;
    assert!(production(&api, Some(999), 77, &[1]).await.is_err());
    api.stale = false;
    let r = production(&api, None, 77, &[1, 201, 202]).await?;
    assert_eq!(r.guilds.len(), 201);
    api.calls.borrow_mut().clear();
    sync_commands(&api, &r, true).await?;
    let calls = api.calls.borrow();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, "/applications/999/commands");
    assert_eq!(calls[1].0, "/applications/999/guilds/1/commands");
    assert_eq!(calls[2].0, "/applications/999/guilds/201/commands");
    Ok(())
}

fn event(kind: &str, data: Value) -> Event {
    Event {
        kind: kind.into(),
        data,
    }
}
fn ready() -> Event {
    event(
        "READY",
        json!({"user":{"id":"999","bot":true},"guilds":[{"id":"1"}]}),
    )
}
fn guild(g: u64) -> Event {
    event(
        "GUILD_CREATE",
        json!({"id":g,"name":"共同服",
        "roles":[{"id":g,"permissions":"1024"}],
        "channels":[{"id":100*g,"type":0,"permission_overwrites":[]},
                    {"id":100*g+1,"type":0,"permission_overwrites":[]}]}),
    )
}
fn message(mid: u64, g: u64, c: u64) -> Event {
    event(
        "MESSAGE_CREATE",
        json!({"id":mid,"channel_id":c,"guild_id":g,"type":0,
            "author":{"id":"11","username":"成员"},"content":"普通发言","mentions":[]}),
    )
}
fn owner(iid: u64, g: u64, c: u64, user: u64) -> Event {
    event(
        "INTERACTION_CREATE",
        json!({"id":iid,"channel_id":c,"guild_id":g,
        "application_id":"999","token":"test","type":2,
        "member":{"user":{"id":user,"username":"成员"}},
        "data":{"name":"dsowner","options":[{"type":1,"name":"总览"}]}}),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn joined_guilds_follow_gateway_settings_and_owner_authorization() -> Test {
    let api = Fake::default();
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let parser = Parser::default();
    let http = HttpClient::new()?;
    let svc = Services::new(&http, &cfg, &parser, "unused", None);
    let r = production(&api, Some(999), 77, &[2]).await?;
    api.calls.borrow_mut().clear();
    let mut engine = Engine::new(&db, &cfg, Some(77))?.with_roll(|| 1.);
    engine
        .settings
        .set(Scope::Channel(101), "enabled", &json!(false))?;
    let mut bot = Bot::new(engine, &db, &cfg, &svc, &http, api.clone(), r)?.with_joined_guilds();
    let at = now();
    bot.event(guild(1), at).await?;
    bot.event(ready(), at).await?;
    bot.event(guild(1), at).await?;
    bot.event(message(500, 2, 200), at).await?;
    assert!(bot.engine.pending(200).is_empty());
    bot.event(guild(2), at).await?;
    for (mid, g, c) in [(501, 1, 100), (502, 1, 101), (503, 1, 200), (504, 2, 201)] {
        bot.event(message(mid, g, c), at).await?;
    }
    assert_eq!(bot.engine.pending(100).len(), 1);
    assert!(bot.engine.pending(101).is_empty());
    assert!(bot.engine.pending(200).is_empty());
    assert_eq!(bot.engine.pending(201).len(), 1);
    for (iid, g, c, user) in [
        (601, 2, 100, 77),
        (602, 1, 100, 77),
        (603, 2, 201, 11),
        (604, 2, 201, 77),
    ] {
        bot.event(owner(iid, g, c, user), at).await?;
    }
    bot.event(event("GUILD_DELETE", json!({"id":2})), at)
        .await?;
    bot.event(owner(605, 2, 201, 77), at).await?;
    bot.event(message(505, 2, 200), at).await?;
    assert!(bot.engine.pending(200).is_empty());
    let calls = api.calls.borrow();
    assert_eq!(calls.len(), 3);
    for (_, body) in &calls[..2] {
        assert!(
            body.as_ref().unwrap()["data"]["content"]
                .as_str()
                .unwrap()
                .contains("只有 bot 主人")
        );
    }
    assert!(
        calls[2].1.as_ref().unwrap()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("花费总览")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn private_interactions_reject_group_guild_or_someone_elses_channel() -> Test {
    let api = Fake::default();
    let db = Store::in_memory()?;
    db.switch_dm(900, 11, 1)?;
    let cfg = AppConfig::default();
    let parser = Parser::default();
    let http = HttpClient::new()?;
    let svc = Services::new(&http, &cfg, &parser, "unused", None);
    let r = production(&api, Some(999), 77, &[]).await?;
    api.calls.borrow_mut().clear();
    let mut engine = Engine::new(&db, &cfg, Some(77))?;
    engine.settings.set(Scope::Guild(1), "dm", &json!(false))?;
    let mut bot = Bot::new(engine, &db, &cfg, &svc, &http, api.clone(), r)?.with_joined_guilds();
    let at = now();
    bot.event(ready(), at).await?;
    bot.event(guild(1), at).await?;
    let opt_out = |iid, cid, uid, kind| {
        event(
            "INTERACTION_CREATE",
            json!({
        "id":iid,"channel_id":cid,"channel":{"id":cid,"type":kind},
        "user":{"id":uid,"username":"成员"},"type":2,"application_id":999,"token":"test",
        "data":{"name":"ds-dm","options":[{"type":1,"name":"更新公告",
            "options":[{"type":3,"name":"值","value":"off"}]}]}}),
        )
    };
    for invalid in [
        opt_out(701, 900, 12, 1),
        opt_out(702, 100, 11, 1),
        opt_out(703, 900, 11, 3),
    ] {
        bot.event(invalid, at).await?;
    }
    assert!(api.calls.borrow().is_empty());
    assert!(!db.announce_off(11)? && !db.announce_off(12)?);
    bot.event(opt_out(704, 900, 11, 1), at).await?;
    assert!(db.announce_off(11)? && !db.announce_off(12)?);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn empty_channel_list_never_implicitly_enables_production() -> Test {
    let api = Fake::default();
    let db = Store::in_memory()?;
    let cfg = AppConfig::default();
    let parser = Parser::default();
    let http = HttpClient::new()?;
    let svc = Services::new(&http, &cfg, &parser, "unused", None);
    let at = now();
    for (channels, direct_messages, joined) in [
        (vec![], false, true),
        (vec![100], true, true),
        (vec![], true, false),
    ] {
        let policy = Restrictions {
            application: 999,
            owner: 77,
            controls: vec![1],
            guilds: vec![1],
            channels,
            direct_messages,
        };
        let engine = Engine::new(&db, &cfg, Some(77))?;
        let mut bot = Bot::new(engine, &db, &cfg, &svc, &http, api.clone(), policy)?;
        if joined {
            bot = bot.with_joined_guilds();
        }
        for e in [
            ready(),
            guild(1),
            guild(2),
            message(501, 1, 101),
            message(502, 2, 200),
            owner(601, 1, 101, 77),
        ] {
            bot.event(e, at).await?;
        }
        assert!(bot.engine.pending(101).is_empty());
        assert!(bot.engine.pending(200).is_empty());
    }
    assert!(api.calls.borrow().is_empty());
    Ok(())
}
