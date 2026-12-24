use dsbot::{
    config::AppConfig,
    discord::{
        commands::{Context, Interaction},
        owner::Owner,
    },
    engine::{Engine, budget::Budget},
    settings::Context as Target,
    store::{CardStore, MemoryStore, Store, usage::UsageRecord},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const T: f64 = 1_800_000_000.;

struct Fixture {
    db: Store,
    cfg: AppConfig,
    cards: CardStore,
    memory: MemoryStore,
}
impl Fixture {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cfg: AppConfig::default(),
            cards: CardStore::in_memory()?,
            memory: MemoryStore::in_memory()?,
        })
    }
    fn runtime(&self) -> rusqlite::Result<(Owner, Engine<'_>, Context<'_>)> {
        Ok((
            Owner::default(),
            Engine::new(&self.db, &self.cfg, Some(42))?.with_memory(
                &self.cards,
                &self.memory,
                T,
            )?,
            Context {
                db: &self.db,
                cfg: &self.cfg,
                owner: Some(42),
                guilds: &[],
                now: T,
            },
        ))
    }
}

fn guilds() -> BTreeMap<u64, Value> {
    [
        (1, "花园", "聊天"),
        (2, "天空", "聊天"),
        (3, "公园", "门口"),
    ]
    .map(|(id, name, ch)| {
        (
            id,
            json!({
                "id":id,"name":name,"roles":[{"id":id,"permissions":"1024"}],
                "channels":[{"id":id*100,"name":ch,"type":0,"permission_overwrites":[]}]
            }),
        )
    })
    .into()
}

fn command(id: u64, path: &str, options: Value) -> Interaction {
    Interaction {
        id,
        kind: 2,
        user: 42,
        guild: Some(1),
        channel: 100,
        display_name: "主人".into(),
        command: "dsowner".into(),
        path: path.into(),
        options,
        focus: None,
        custom_id: String::new(),
    }
}

fn click(response: &Value, confirm: bool) -> Interaction {
    let mut i = command(99, "", json!({}));
    i.command.clear();
    i.kind = 3;
    i.custom_id =
        response["data"]["components"][0]["components"][usize::from(!confirm)]["custom_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no buttons: {response}"))
            .to_string();
    assert!(i.custom_id.starts_with("p8owner:"));
    i
}

fn message(response: &Value) -> &str {
    response["data"]["content"].as_str().unwrap()
}

#[test]
fn owner_only_settings_autocomplete_and_overview() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let guilds = guilds();
    let mut i = command(
        1,
        "设置",
        json!({"参数":"每日预算美元","值":"4.5","服务器id":"1"}),
    );
    let target = Target {
        guild_id: Some(1),
        ..Default::default()
    };
    let key = "daily_budget_usd";
    i.user = 88;
    owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert!(engine.settings.origin(key, target).is_none());
    i.kind = 4;
    i.focus = Some("参数".into());
    let denied = owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert_eq!(denied["data"]["choices"], json!([]));
    i.user = 42;
    let allowed = owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert_eq!(allowed["data"]["choices"][0]["value"], key);
    i.kind = 2;
    i.focus = None;
    let response = owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert_eq!(response["data"]["flags"], 64);
    assert_eq!(engine.settings.get(key, target), Some(&json!(4.5)));
    i.options["值"] = "-1".into();
    owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert_eq!(engine.settings.get(key, target), Some(&json!(4.5)));
    let day = Budget::new(ctx.db, ctx.cfg)?.day(T)?;
    ctx.db.record_usage(&UsageRecord {
        ts: T,
        day: &day,
        guild_id: 1,
        channel_id: 100,
        kind: "mention",
        cost: 0.125,
        outcome: "uncertain",
        ..Default::default()
    })?;
    let overview = owner.handle(&command(2, "总览", json!({})), &mut engine, &ctx, &guilds)?;
    let text = message(&overview);
    assert!(
        text.contains("花园")
            && text.contains("0.1250")
            && text.contains("4.5")
            && text.contains("调用 1 次")
            && text.contains("含 1 笔待核对估算")
    );
    i.options["值"] = "默认".into();
    owner.handle(&i, &mut engine, &ctx, &guilds)?;
    assert!(engine.settings.origin(key, target).is_none());
    Ok(())
}

#[test]
fn unavailable_and_out_of_scope_guilds_cannot_be_modified() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    guilds.get_mut(&2).unwrap()["unavailable"] = true.into();
    for gid in [2, 88] {
        let target = Target {
            guild_id: Some(gid),
            ..Default::default()
        };
        let i = command(
            1,
            "设置",
            json!({"参数":"允许回应","服务器id":gid.to_string(),"值":"关"}),
        );
        let response = owner.handle(&i, &mut engine, &ctx, &guilds)?;
        assert!(message(&response).contains("不可用"));
        assert!(engine.settings.origin("enabled", target).is_none());
        let join = command(
            2,
            "服务器组 连起来",
            json!({"服务器":gid.to_string(),"连到":"1"}),
        );
        let response = owner.handle(&join, &mut engine, &ctx, &guilds)?;
        assert!(response["data"]["components"].is_null());
        let connect = command(
            3,
            "chatsync 连通",
            json!({"频道":(gid*100).to_string(),"连到":"100"}),
        );
        let response = owner.handle(&connect, &mut engine, &ctx, &guilds)?;
        assert!(response["data"]["components"].is_null());
    }
    assert!(ctx.db.groups()?.is_empty() && ctx.db.syncs()?.is_empty());
    Ok(())
}

#[test]
fn card_erasure_is_bound_to_user_guild_channel_and_one_time_confirmation() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, mut ctx) = f.runtime()?;
    let guilds = guilds();
    f.cards.put(1, 9, "名字", "卡片秘密", "manual", T)?;
    f.cards.put(2, 9, "名字", "卡片秘密", "manual", T)?;
    f.cards.put(2, 11, "另一个", "卡片秘密", "manual", T)?;
    let note = f.memory.dm_add(9, "记忆秘密", true, "manual", T)?;
    let start = |id| command(id, "删除人设卡", json!({"用户id":"9"}));
    let preview = owner.handle(&start(1), &mut engine, &ctx, &guilds)?;
    assert!(!preview.to_string().contains("秘密"));
    let mut press = click(&preview, true);
    press.user = 10;
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    press.user = 42;
    press.guild = Some(2);
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    press.guild = Some(1);
    press.channel = 200;
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    press.channel = 100;
    owner.handle(&click(&preview, false), &mut engine, &ctx, &guilds)?;
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    let preview = owner.handle(&start(2), &mut engine, &ctx, &guilds)?;
    ctx.now += 121.;
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(f.cards.get(1, 9)?.is_some() && f.memory.dm_get(9, note)?.is_some());
    let stale = owner.handle(&start(4), &mut engine, &ctx, &guilds)?;
    let newer = f.memory.dm_add(9, "新记忆", false, "manual", ctx.now)?;
    let blocked = owner.handle(&click(&stale, true), &mut engine, &ctx, &guilds)?;
    assert!(message(&blocked).contains("变化"));
    assert!(f.memory.dm_get(9, newer)?.is_some());
    let preview = owner.handle(&start(3), &mut engine, &ctx, &guilds)?;
    let press = click(&preview, true);
    let done = owner.handle(&press, &mut engine, &ctx, &guilds)?;
    assert_eq!(done["type"], 7);
    assert_eq!(done["data"]["components"], json!([]));
    assert!(!done.to_string().contains("秘密"));
    assert!(
        f.cards.get(1, 9)?.is_none()
            && f.cards.get(2, 9)?.is_none()
            && f.memory.dm_get(9, note)?.is_none()
    );
    assert!(f.cards.get(2, 11)?.is_some());
    let fresh = f
        .memory
        .dm_add(9, "新记忆", false, "manual", ctx.now + 1.)?;
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    assert!(f.memory.dm_get(9, fresh)?.is_some());
    Ok(())
}

#[test]
fn groups_recheck_membership_before_link_and_leave() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let guilds = guilds();
    let link = |n, g| command(n, "服务器组 连起来", json!({"服务器":g,"连到":"2"}));
    let stale = owner.handle(&link(1, "1"), &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.groups()?.is_empty());
    let preview = owner.handle(&link(2, "3"), &mut engine, &ctx, &guilds)?;
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.group_of(2)?.is_some());
    let denied = owner.handle(&click(&stale, true), &mut engine, &ctx, &guilds)?;
    assert!(message(&denied).contains("变化"));
    assert!(ctx.db.group_of(1)?.is_none());
    let groups = owner.handle(
        &command(3, "服务器组 查看", json!({})),
        &mut engine,
        &ctx,
        &guilds,
    )?;
    assert!(message(&groups).contains("天空"));
    let preview = owner.handle(
        &command(4, "服务器组 退出", json!({"服务器":"3"})),
        &mut engine,
        &ctx,
        &guilds,
    )?;
    assert!(ctx.db.group_of(3)?.is_some());
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.groups()?.is_empty());
    Ok(())
}

#[test]
fn chatsync_rechecks_public_status_and_disconnects_missing_channels() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    let link = |n, first| {
        command(
            n,
            "chatsync 连通",
            json!({"频道":first,"连到":"天空 · #聊天"}),
        )
    };
    let ambiguous = owner.handle(&link(1, "聊天"), &mut engine, &ctx, &guilds)?;
    assert!(message(&ambiguous).contains("同名"));
    let preview = owner.handle(&link(2, "<#100>"), &mut engine, &ctx, &guilds)?;
    guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = true.into();
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.syncs()?.is_empty() && owner.take_notices().is_empty());
    let private = owner.handle(&link(3, "100"), &mut engine, &ctx, &guilds)?;
    assert!(private["data"]["components"].is_null());
    guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = false.into();
    let preview = owner.handle(&link(4, "<#100>"), &mut engine, &ctx, &guilds)?;
    let press = click(&preview, true);
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.sync_of(200)?.is_some());
    // 要写明和哪个服务器的哪个频道共用。
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 2);
    for (cid, text) in &notices {
        assert_eq!(
            text.contains("和「天空」#聊天连通了"),
            *cid == 100,
            "{text}"
        );
    }
    owner.handle(&press, &mut engine, &ctx, &guilds)?;
    assert!(owner.take_notices().is_empty());
    guilds.remove(&1);
    let unavailable = owner.handle(&link(5, "#门口"), &mut engine, &ctx, &guilds)?;
    assert!(unavailable["data"]["components"].is_null());
    let mut disconnect = command(6, "chatsync 断开", json!({"频道":"100"}));
    disconnect.kind = 4;
    disconnect.focus = Some("频道".into());
    let choices = owner.handle(&disconnect, &mut engine, &ctx, &guilds)?;
    assert_eq!(choices["data"]["choices"][0]["value"], "100");
    disconnect.kind = 2;
    let preview = owner.handle(&disconnect, &mut engine, &ctx, &guilds)?;
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(ctx.db.syncs()?.is_empty());
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 200);
    assert!(notices[0].1.contains("不再连通了"), "{notices:?}");
    Ok(())
}
