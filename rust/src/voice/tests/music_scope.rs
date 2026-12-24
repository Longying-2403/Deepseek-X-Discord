//! 用真实命令入口回放禁用区域的点歌、队列和停止操作。语音端只收取内存指令。
use super::{Mock, SCOPE};
use crate::{
    config::AppConfig,
    discord::{
        Bot, Restrictions,
        gateway::Event,
        rest::{Api, DiscordError},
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
type Client<'a> = Bot<'a, Callback, HttpClient>;

#[derive(Clone, Default)]
struct Callback(Rc<RefCell<Option<Value>>>);

impl Api for Callback {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        assert_eq!(method, "POST");
        if path == "/channels/10/messages" {
            assert!(self.0.replace(body).is_none());
            return Ok(json!({"id":1001}));
        }
        assert!(path.ends_with("/callback"));
        assert!(self.0.replace(body).is_none());
        Ok(Value::Null)
    }
    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Result<Value, DiscordError> {
        unreachable!()
    }
}

impl Callback {
    async fn command(
        &self,
        bot: &mut Client<'_>,
        id: u64,
        user: u64,
        name: &str,
        kind: u64,
    ) -> Value {
        let mut op = json!({"type":1,"name":name});
        if name == "播放" || kind == 4 {
            op["options"] = json!([{"type":3,"name":"歌","value":"样例甲","focused":kind==4}]);
        }
        let data = json!({
            "id":id, "channel_id":10, "guild_id":1, "application_id":900,
            "token":"test", "type":kind, "member":{"user":{"id":user,"username":"甲"}},
            "data":{"name":"ds-music","options":[op]}
        });
        bot.event(
            Event {
                kind: "INTERACTION_CREATE".into(),
                data,
            },
            4.,
        )
        .await
        .unwrap();
        self.0.take().expect("命令必须有回执")
    }
}

async fn online(bot: &mut Client<'_>, thread: bool) -> rusqlite::Result<()> {
    let mut guild = json!({
        "id":1, "name":"测试服", "roles":[{"id":1,"permissions":"1024"}],
        "channels":[
            {"id":30,"type":4,"permission_overwrites":[]},
            {"id":11,"type":0,"parent_id":30,"permission_overwrites":[]},
            {"id":20,"type":2,"permission_overwrites":[]}
        ],
        "voice_states":[{"channel_id":20,"user_id":7}]
    });
    if thread {
        guild["threads"] = json!([{"id":10,"type":11,"parent_id":11}]);
    } else {
        guild["channels"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":10,"type":0,"parent_id":30,"permission_overwrites":[]}));
    }
    for (kind, data) in [
        (
            "READY",
            json!({"user":{"id":900,"bot":true},"guilds":[{"id":1}]}),
        ),
        ("GUILD_CREATE", guild),
    ] {
        bot.event(
            Event {
                kind: kind.into(),
                data,
            },
            1.,
        )
        .await?;
    }
    Ok(())
}

fn policy() -> Restrictions {
    Restrictions {
        application: SCOPE.application,
        owner: 77,
        controls: vec![],
        guilds: vec![1],
        channels: vec![10],
        direct_messages: false,
    }
}

#[tokio::test]
async fn disabled_music_uses_current_text_channel_parent_and_category() -> Test {
    let (cfg, parser, http) = (AppConfig::default(), Parser::default(), HttpClient::new()?);
    for (thread, scope) in [
        (false, Scope::Channel(10)),
        (false, Scope::Category(30)),
        (false, Scope::Guild(1)),
        (false, Scope::Global),
        (true, Scope::Channel(11)),
        (true, Scope::Category(30)),
    ] {
        let mut m = Mock::new(true);
        let api = Callback::default();
        let db = Store::in_memory()?;
        let svc = Services::new(&http, &cfg, &parser, "unused", None).with_voice(m.voice.clone());
        let engine = Engine::new(&db, &cfg, None)?;
        let mut bot = Bot::new(engine, &db, &cfg, &svc, &http, api.clone(), policy())?;
        online(&mut bot, thread).await?;
        bot.engine.settings.set(scope, "enabled", &json!(false))?;
        let denied = api.command(&mut bot, 101, 7, "播放", 2).await;
        m.quiet();
        assert!(!m.voice.active());
        assert_eq!(denied["data"]["flags"], 64);
        assert!(
            denied["data"]["content"]
                .as_str()
                .unwrap()
                .contains("回应的区域")
        );
        // 与文字消息一致，显式的本频道设置可覆盖上级设置。
        bot.engine
            .settings
            .set(Scope::Channel(10), "enabled", &json!(true))?;
        api.command(&mut bot, 102, 7, "播放", 2).await;
        assert_eq!(m.receive("join")["channel_id"], 20);
        m.quiet();
    }
    Ok(())
}

#[tokio::test]
async fn disabling_music_hides_queue_and_allows_only_listeners_to_stop() -> Test {
    let (cfg, parser, http) = (AppConfig::default(), Parser::default(), HttpClient::new()?);
    let mut m = Mock::new(true);
    let api = Callback::default();
    let db = Store::in_memory()?;
    let svc = Services::new(&http, &cfg, &parser, "unused", None).with_voice(m.voice.clone());
    let mut bot = Bot::new(
        Engine::new(&db, &cfg, None)?,
        &db,
        &cfg,
        &svc,
        &http,
        api.clone(),
        policy(),
    )?;
    online(&mut bot, false).await?;
    api.command(&mut bot, 201, 7, "播放", 2).await;
    m.join();
    m.receive("play");
    let visible = api.command(&mut bot, 202, 7, "删除", 4).await;
    assert_eq!(visible["data"]["choices"].as_array().unwrap().len(), 1);
    bot.engine
        .settings
        .set(Scope::Channel(10), "enabled", &json!(false))?;
    let hidden = api.command(&mut bot, 203, 7, "删除", 4).await;
    assert_eq!(hidden["type"], 8);
    assert_eq!(hidden["data"]["choices"], json!([]));
    for (n, name) in ["队列", "删除", "暂停", "继续", "清空", "切歌", "播放"]
        .into_iter()
        .enumerate()
    {
        let reply = api.command(&mut bot, 210 + n as u64, 7, name, 2).await;
        assert_eq!(reply["data"]["flags"], 64);
        assert!(!reply.to_string().contains("样例甲"));
    }
    api.command(&mut bot, 220, 9, "停止", 2).await;
    assert!(m.voice.connected());
    m.quiet();
    api.command(&mut bot, 221, 7, "停止", 2).await;
    m.receive("stop");
    m.receive("leave");
    m.quiet();
    Ok(())
}

#[tokio::test]
async fn voice_notices_require_enabled_channel_when_queued_and_delivered() -> Test {
    let (cfg, parser, http) = (AppConfig::default(), Parser::default(), HttpClient::new()?);
    // 原频道始终允许、调度时禁用、排队中禁用、排队时移入禁用分类。
    for (before_tick, after_tick, moved) in [
        (true, true, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut m = Mock::new(true);
        let api = Callback::default();
        let db = Store::in_memory()?;
        let svc = Services::new(&http, &cfg, &parser, "unused", None).with_voice(m.voice.clone());
        let mut bot = Bot::new(
            Engine::new(&db, &cfg, None)?,
            &db,
            &cfg,
            &svc,
            &http,
            api.clone(),
            policy(),
        )?;
        online(&mut bot, false).await?;
        api.command(&mut bot, 301, 7, "播放", 2).await;
        m.join();
        m.receive("play");
        bot.event(
            Event {
                kind: "VOICE_WORKER_EXIT".into(),
                data: Value::Null,
            },
            5.,
        )
        .await?;
        if !before_tick {
            bot.engine
                .settings
                .set(Scope::Category(30), "enabled", &json!(false))?;
        }
        bot.engine
            .settings
            .set(Scope::Category(31), "enabled", &json!(false))?;
        bot.tick(6.).await?;
        if moved {
            bot.event(
                Event {
                    kind: "CHANNEL_UPDATE".into(),
                    data: json!({"id":10, "guild_id":1, "parent_id":31, "type":0}),
                },
                7.,
            )
            .await?;
        }
        if before_tick != after_tick {
            bot.engine
                .settings
                .set(Scope::Category(30), "enabled", &json!(after_tick))?;
        }
        bot.drain().await?;
        let notice = api.0.take();
        if before_tick && after_tick && !moved {
            assert!(
                notice.unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("语音连接中断")
            );
        } else {
            assert!(notice.is_none());
        }
    }
    Ok(())
}
