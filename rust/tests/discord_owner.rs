use dsbot::{
    config::AppConfig,
    discord::{
        commands::{Context, Interaction},
        owner::Owner,
    },
    engine::{Engine, budget::Budget},
    settings::{Context as Target, Scope},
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
    for (cid, _, text) in &notices {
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
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    for reply in [&preview, &done] {
        assert!(message(reply).contains("「别的服务器」#聊天"));
        assert!(message(reply).contains("找不到该文字频道或服务器不可用"));
    }
    assert!(ctx.db.syncs()?.is_empty());
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 200);
    assert!(notices[0].2.contains("不再连通了"), "{notices:?}");
    Ok(())
}

#[test]
fn joining_a_group_warns_about_limits_and_reports_what_moved() -> rusqlite::Result<()> {
    let mut f = Fixture::new()?;
    f.cfg.engine.memory_max_entries = 2;
    f.cfg.bot.shared_cards = false;
    f.memory.add(2, "天空的事", "command", T, Some(2))?;
    for text in ["花园一", "花园二"] {
        f.memory.add(1, text, "command", T, Some(1))?;
    }
    f.cards.put(1, 9, "名字", "卡", "manual", T)?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let guilds = guilds();
    let empty = command(1, "服务器组 查看", json!({}));
    let none = owner.handle(&empty, &mut engine, &ctx, &guilds)?;
    assert!(
        message(&none).starts_with("还没有服务器组（Beta 功能）。用 `/dsowner 服务器组 连起来")
    );
    let link = command(2, "服务器组 连起来", json!({"服务器":"1","连到":"2"}));
    let preview = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    let text = message(&preview);
    for part in [
        "把花园（1）和天空（2）连成一组？",
        "新加 2 条（一模一样的不重复记），一共 3 条，超过上限 2 条：⚠️ 删到 1 条以内之前不会记新的",
        "最好先备份 `data/` 文件夹再连",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    let text = message(&done);
    for part in [
        "已把花园（1）连进组 1，现在组里有：天空（2）、花园（1）。",
        "长期记忆并进来 2 条，组里现在 3 条；人设卡搬过去 1 张。",
        "⚠️ 长期记忆超过上限 2 条了：删到 1 条以内之前不会记新的。",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    let list = owner.handle(&empty, &mut engine, &ctx, &guilds)?;
    assert!(
        message(&list).contains("组 1：天空（2）、花园（1） · 共用人设卡 1 张、长期记忆 3 条"),
        "{list}"
    );
    let leave = command(3, "服务器组 退出", json!({"服务器":"1"}));
    let preview = owner.handle(&leave, &mut engine, &ctx, &guilds)?;
    let text = message(&preview);
    assert!(
        text.contains("花园（1）会带走一份组里现在的长期记忆（3 条）"),
        "{text}"
    );
    assert!(text.contains("组里只剩天空（2）：组就散了"), "{text}");
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    let text = message(&done);
    assert!(text.contains("花园（1）已经退出组 1，带走了"), "{text}");
    assert!(text.contains("组里只剩天空（2），组散了"), "{text}");
    Ok(())
}

#[test]
fn linking_channels_explains_costs_and_names_where_no_notice_went() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    // bot 在「天空」的那个频道里不能发言。
    let me = json!([{"user":{"id":"999"},"roles":[]}]);
    guilds.get_mut(&2).unwrap()["members"] = me;
    engine
        .settings
        .set(Scope::Channel(200), "enabled", &json!("关"))
        .unwrap();
    let link = command(1, "chatsync 连通", json!({"频道":"100","连到":"200"}));
    let preview = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    let text = message(&preview);
    for part in [
        "把「花园」#聊天和「天空」#聊天连通？",
        "费用会比各聊各的高一些。还没备份过的话，最好先备份 `data/` 文件夹。",
        "⚠️ 「天空」#聊天没开“允许回应”，bot 目前不会处理那里的新消息",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    assert!(!text.contains("「花园」#聊天没开"));
    assert!(!text.contains("没有查看频道的权限"));
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    let text = message(&done);
    assert!(
        text.ends_with("⚠️ 在「天空」#聊天没发说明（那里没开“允许回应”）。请手动告知频道成员。"),
        "{text}"
    );
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].0, notices[0].1.as_str()),
        (100, "「花园」#聊天")
    );

    // 加进已经有的组：组里原来都在同一个服务器，连进来就跨服务器了。
    let third = command(2, "chatsync 连通", json!({"频道":"300","连到":"100"}));
    let preview = owner.handle(&third, &mut engine, &ctx, &guilds)?;
    let text = message(&preview);
    assert!(text.contains("把「公园」#门口加进连通组 1（"), "{text}");
    assert!(text.contains("「天空」#聊天没开“允许回应”"));
    assert!(
        text.contains("「公园」#门口也会看到组里已经共用的记录"),
        "{text}"
    );
    owner.handle(&click(&preview, false), &mut engine, &ctx, &guilds)?;

    let missing = command(3, "chatsync 连通", json!({"频道":"777","连到":"300"}));
    let why = owner.handle(&missing, &mut engine, &ctx, &guilds)?;
    assert!(
        message(&why).starts_with("没连成：bot 看不到文字频道 777"),
        "{why}"
    );

    let list = command(4, "chatsync 查看", json!({}));
    guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = true.into();
    let shown = owner.handle(&list, &mut engine, &ctx, &guilds)?;
    assert!(
        message(&shown).contains("「天空」#聊天、「花园」#聊天（⚠️ 现在不是公开频道：连通暂停）"),
        "{shown}"
    );
    let leave = command(5, "chatsync 断开", json!({"频道":"200"}));
    let preview = owner.handle(&leave, &mut engine, &ctx, &guilds)?;
    let text = message(&preview);
    assert!(text.contains("让「天空」#聊天断开连通组 1？"), "{text}");
    assert!(text.contains("组里只剩「花园」#聊天：组就散了"), "{text}");
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(
        message(&done).starts_with(
            "连通组 1 散了，共用的记录删掉了。「天空」#聊天、「花园」#聊天拿回了自己那部分聊天。"
        ),
        "{done}"
    );
    Ok(())
}

#[test]
fn ce_check_read_only_channel() -> rusqlite::Result<()> {
    use dsbot::engine::Step;
    use dsbot::models::{ChannelInfo, IncomingMessage};
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    guilds.get_mut(&2).unwrap()["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    guilds.get_mut(&1).unwrap()["roles"][0]["permissions"] = "3072".into();
    let link = command(1, "chatsync 连通", json!({"频道":"100","连到":"200"}));
    let preview = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    for part in [
        "「天空」#聊天是只读频道",
        "内容仍会进入共用聊天记录",
        "无法在这里回复或发送连通说明",
    ] {
        assert!(message(&preview).contains(part), "{preview}");
    }
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(message(&done).contains("在「天空」#聊天没发说明（bot 只能查看，不能发送消息）"));
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 100);
    assert!(f.db.sync_of(200)?.is_some());
    let msg = |id, cid, gid, text: &str| IncomingMessage {
        message_id: id,
        channel_id: cid,
        guild_id: gid,
        author_id: 11,
        author_name: "甲".into(),
        text: text.into(),
        mentions_bot: true,
        ..Default::default()
    };
    let info = ChannelInfo {
        bot_name: "小D".into(),
        ..Default::default()
    };
    assert!(engine.handle_message(msg(10, 200, 2, "只读频道原文"), T + 1.)?);
    let Step::Request(r) = engine.start(200, &info, T + 1.)? else {
        panic!("无模型请求")
    };
    let model = dsbot::models::Completion {
        content: json!({"actions":[{"type":"reply","messages":["好"]}]}).to_string(),
        ..Default::default()
    };
    drop(engine.finish(r, Ok(model), T + 2.)?);
    assert!(engine.handle_message(msg(20, 100, 1, "聊什么"), T + 3.)?);
    let Step::Request(r) = engine.start(100, &info, T + 3.)? else {
        panic!("另一个服务器无请求")
    };
    let visible = json!(r.payload()).to_string().contains("只读频道原文");
    assert!(visible, "只读不应改变共用聊天记录的行为");
    assert!(!message(&preview).contains("听不到"));
    Ok(())
}

#[test]
fn link_rechecks_bot_overwrites_before_confirming() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    let g = guilds.get_mut(&1).unwrap();
    g["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    g["roles"][0]["permissions"] = "3072".into();
    g["channels"][0]["permission_overwrites"] =
        json!([{"id":"999","type":1,"deny":"2048","allow":"0"}]);
    let link = command(1, "chatsync 连通", json!({"频道":"100","连到":"200"}));
    let preview = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    assert!(message(&preview).contains("「花园」#聊天是只读频道"));
    assert!(message(&preview).contains("暂时无法确认 bot 在「天空」#聊天的权限"));
    guilds.get_mut(&1).unwrap()["channels"][0]["permission_overwrites"][0]["deny"] = "1024".into();
    let expired = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(message(&expired).contains("状态或权限已变化"));
    assert!(f.db.syncs()?.is_empty() && owner.take_notices().is_empty());
    let refreshed = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    assert!(message(&refreshed).contains("「花园」#聊天不会收到说明（bot 没有查看频道的权限）"));
    assert!(!message(&refreshed).contains("只读频道"));
    Ok(())
}

#[test]
fn ce_check_missing_disconnect_notice() -> rusqlite::Result<()> {
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    let link = command(1, "chatsync 连通", json!({"频道":"100","连到":"200"}));
    let preview = owner.handle(&link, &mut engine, &ctx, &guilds)?;
    owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    owner.take_notices();
    guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = true.into();
    guilds.get_mut(&1).unwrap()["channels"][0]["name"] = "私密新名称".into();
    let leave = command(2, "chatsync 断开", json!({"频道":"200"}));
    let preview = owner.handle(&leave, &mut engine, &ctx, &guilds)?;
    let result = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    let notices = owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 200);
    assert!(!notices[0].2.contains("私密新名称"));
    assert!(!message(&preview).contains("各发一条说明"));
    for reply in [&preview, &result] {
        let text = message(reply);
        assert!(
            text.contains("⚠") && text.contains("「花园」#聊天"),
            "{text}"
        );
        assert!(
            text.contains("频道不再公开") && !text.contains("私密新名称"),
            "{text}"
        );
    }
    assert!(message(&result).contains("没发说明"));
    Ok(())
}

#[test]
fn long_disconnect_receipts_keep_the_operation_and_count_unlisted_warnings() -> rusqlite::Result<()>
{
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    guilds.get_mut(&1).unwrap()["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    guilds.get_mut(&1).unwrap()["roles"][0]["permissions"] = "3072".into();
    let long_name = "🌠".repeat(58);
    for id in 401..=430 {
        f.db.link_channels((id, 4, &format!("{id}{long_name}")), (100, 1, "聊天"), T)
            .unwrap();
    }
    let leave = command(1, "chatsync 断开", json!({"频道":"100"}));
    let preview = owner.handle(&leave, &mut engine, &ctx, &guilds)?;
    let done = owner.handle(&click(&preview, true), &mut engine, &ctx, &guilds)?;
    assert!(message(&preview).starts_with("让「花园」#聊天断开连通组"));
    assert!(message(&done).starts_with("「花园」#聊天已经断开连通组"));
    for reply in [&preview, &done] {
        let text = message(reply);
        assert!(text.encode_utf16().count() <= 2000);
        let shown = text.matches("找不到该文字频道").count();
        assert!(shown > 0);
        assert!(
            text.contains(&format!("另有 {} 条频道提示未显示", 30 - shown)),
            "{text}"
        );
    }
    Ok(())
}

#[test]
fn ce_check_balance_warning() -> rusqlite::Result<()> {
    use dsbot::engine::{Failure, Step};
    use dsbot::models::{ChannelInfo, IncomingMessage};
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let mut guilds = guilds();
    let m = IncomingMessage {
        message_id: 77,
        channel_id: 100,
        guild_id: 1,
        author_id: 11,
        author_name: "甲".into(),
        text: "你好".into(),
        mentions_bot: true,
        ..Default::default()
    };
    assert!(engine.handle_message(m, T - 2.)?);
    let Step::Request(r) = engine.start(100, &ChannelInfo::default(), T - 2.)? else {
        panic!()
    };
    drop(engine.finish(
        r,
        Err(Failure::Rejected {
            status: Some(402),
            usage: None,
        }),
        T - 1.,
    )?);
    let single = owner.handle(&command(6, "总览", json!({})), &mut engine, &ctx, &guilds)?;
    assert!(message(&single).contains("余额不足"));
    assert!(single["data"]["components"].is_null());
    for id in 4..=70 {
        guilds.insert(
            id,
            json!({"id":id,"name":format!("第{id}个模拟测试服务器{}", "🌠".repeat(45))}),
        );
    }
    let mut page = owner.handle(&command(7, "总览", json!({})), &mut engine, &ctx, &guilds)?;
    assert_eq!(page["data"]["flags"], 64);
    let first = message(&page).to_owned();
    let mut denied = click(&page, true);
    denied.user = 88;
    assert!(!message(&owner.handle(&denied, &mut engine, &ctx, &guilds)?).contains("合计"));
    let mut shown = Vec::new();
    for n in 1..=guilds.len() {
        let text = message(&page);
        assert!(text.encode_utf16().count() <= 2000);
        let mut lines = text.lines();
        assert!(lines.next().unwrap().contains("合计"));
        assert!(lines.next().unwrap().contains("余额不足"));
        assert!(
            lines
                .next_back()
                .unwrap()
                .starts_with(&format!("第 {n} / "))
        );
        for row in lines {
            assert!(row.contains("调用 "));
            let (_, tail) = row.split_once('（').unwrap();
            let (id, _) = tail.split_once("）　$").unwrap();
            shown.push(id.parse::<u64>().unwrap());
        }
        let last = page["data"]["components"][0]["components"][0]["label"] == "回到首页";
        page = owner.handle(&click(&page, true), &mut engine, &ctx, &guilds)?;
        assert_eq!(page["type"], 7);
        if last {
            break;
        }
    }
    assert_eq!(message(&page), first);
    shown.sort_unstable();
    assert_eq!(shown, guilds.keys().copied().collect::<Vec<_>>());

    // 翻页时暂停已结束、服务器只剩一页，按钮也应一起清掉。
    guilds.retain(|&id, _| id <= 3);
    let later = Context {
        now: T + 3601.,
        ..ctx
    };
    let fresh = owner.handle(&click(&page, true), &mut engine, &later, &guilds)?;
    assert!(!message(&fresh).contains("暂停中"));
    assert_eq!(fresh["data"]["components"], json!([]));
    Ok(())
}

/// 点确认时频道里正说着话：先不改，按钮留着，说完再点一次就成。
#[test]
fn a_busy_channel_keeps_the_confirm_button() -> rusqlite::Result<()> {
    use dsbot::engine::Step;
    use dsbot::models::{ChannelInfo, IncomingMessage};
    let f = Fixture::new()?;
    let (mut owner, mut engine, ctx) = f.runtime()?;
    let guilds = guilds();
    for (mid, path, options) in [
        (10, "chatsync 连通", json!({"频道":"100","连到":"200"})),
        (11, "chatsync 断开", json!({"频道":"100"})),
    ] {
        let call = IncomingMessage {
            message_id: mid,
            channel_id: 100,
            guild_id: 1,
            author_id: 11,
            author_name: "甲".into(),
            text: "在吗".into(),
            mentions_bot: true,
            ..Default::default()
        };
        let linked = path.ends_with("断开");
        let preview = owner.handle(&command(1, path, options), &mut engine, &ctx, &guilds)?;
        assert!(engine.handle_message(call, T + 1.)?);
        let talking = engine.start(100, &ChannelInfo::default(), T + 1.)?;
        assert!(matches!(talking, Step::Request(_)));
        let press = click(&preview, true);
        let wait = owner.handle(&press, &mut engine, &ctx, &guilds)?;
        assert_eq!(wait["type"], 4, "{wait}");
        assert!(message(&wait).contains("再点一次"), "{wait}");
        assert_eq!(f.db.sync_of(100)?.is_some(), linked);
        drop(talking);
        engine.handle_delete(100, &[mid])?;
        let done = owner.handle(&press, &mut engine, &ctx, &guilds)?;
        assert_eq!(done["type"], 7, "{done}");
        assert_eq!(f.db.sync_of(100)?.is_some(), !linked, "{done}");
        let late = owner.handle(&press, &mut engine, &ctx, &guilds)?;
        assert!(message(&late).contains("已失效"), "{late}");
    }
    Ok(())
}
