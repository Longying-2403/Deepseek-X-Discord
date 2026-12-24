//! 从 Discord 交互到三个本地库。所有测试只接收模拟事件。
use dsbot::{
    config::AppConfig,
    discord::{
        admin::{Admin, AdminInput},
        commands::{Context, parse},
    },
    engine::Engine,
    files::{MemeLibrary, Parser},
    models::{ChannelPlace, Usage},
    net::HttpClient,
    settings::Scope,
    store::{CardStore, MemoryStore, Store, reminders::Reminder, usage::UsageRecord},
};
use serde_json::{Value, json};

const NOW: f64 = 1_790_000_000.;
type Test = rusqlite::Result<()>;

struct App {
    db: Store,
    memory: MemoryStore,
    cards: CardStore,
    cfg: AppConfig,
    guild: Value,
    parser: Parser,
    http: HttpClient,
    _temp: tempfile::TempDir,
}
struct Session<'a> {
    app: &'a App,
    e: Engine<'a>,
    admin: Admin,
    now: f64,
    id: u64,
}

fn event(kind: u64, data: Value) -> Value {
    json!({"type":kind,"id":"100","application_id":"33","guild_id":"1","channel_id":"10","member":{"user":{"id":"11","username":"甲"},"permissions":"32"},"data":data})
}
fn slash(path: &str, options: Value) -> Value {
    let (group, child) = path
        .split_once(' ')
        .map(|(a, b)| (Some(a), b))
        .unwrap_or((None, path));
    let mut command = json!({"name":child,"type":1,"options":options});
    if let Some(name) = group {
        command = json!({"name":name,"type":2,"options":[command]});
    }
    event(2, json!({"name":"dsadmin","options":[command]}))
}
fn edit(form: &Value, text: &str) -> Value {
    event(
        5,
        json!({"custom_id":form["data"]["custom_id"],"components":[{"type":18,"component":{"type":4,"custom_id":"text","value":text}}]}),
    )
}
fn button(msg: &Value) -> Value {
    event(
        3,
        json!({"custom_id":msg["data"]["components"][0]["components"][0]["custom_id"]}),
    )
}
fn setting(key: &str, value: &str, scope: &str) -> Value {
    slash(
        "设置",
        json!([{"name":"参数","type":3,"value":key},{"name":"值","type":3,"value":value},{"name":"范围","type":3,"value":scope}]),
    )
}
fn content(v: &Value) -> &str {
    v["data"]["content"].as_str().unwrap()
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.bot.meme_dir = tmp.path().join("public").display().to_string();
        cfg.bot.server_meme_dir = tmp.path().join("private").display().to_string();
        Ok(Self {
            db: Store::in_memory()?,
            memory: MemoryStore::in_memory()?,
            cards: CardStore::in_memory()?,
            cfg,
            guild: json!({"id":"1","channels":[
                {"id":"12","type":4,"name":"闲聊区","position":1},{"id":"10","type":0,"parent_id":"12","permission_overwrites":[]},
                {"id":"14","type":5,"permission_overwrites":[{"id":"33","type":1,"deny":"2048","allow":"0"}]},
                {"id":"15","type":0,"permission_overwrites":[]}],
                "threads":[{"id":"13","type":11,"parent_id":"10"}],
                "members":[{"user":{"id":"33"},"roles":["17"]}],
                "roles":[{"id":"1","permissions":"1024"},{"id":"17","permissions":"2048"}]}),
            parser: Parser::default(),
            http: HttpClient::new().unwrap(),
            _temp: tmp,
        })
    }
    fn session(&self) -> rusqlite::Result<Session<'_>> {
        Ok(Session {
            app: self,
            e: Engine::new(&self.db, &self.cfg, None)?.with_memory(
                &self.cards,
                &self.memory,
                NOW,
            )?,
            admin: Admin::default(),
            now: NOW,
            id: 100,
        })
    }
}

impl Session<'_> {
    async fn run(&mut self, mut event: Value) -> rusqlite::Result<Value> {
        self.id += 1;
        event["id"] = json!(self.id.to_string());
        let i = parse(&event, None, None).expect("有效管理交互");
        let ctx = Context {
            db: &self.app.db,
            cfg: &self.app.cfg,
            owner: None,
            guilds: &[],
            now: self.now,
        };
        let out = self
            .admin
            .handle(
                &i,
                &mut self.e,
                &ctx,
                AdminInput {
                    event: &event,
                    guild: &self.app.guild,
                    parser: &self.app.parser,
                    http: &self.app.http,
                },
            )
            .await?;
        if out["type"] == 4 {
            assert_eq!(out["data"]["flags"], 64);
            assert_eq!(out["data"]["allowed_mentions"]["parse"], json!([]));
        }
        Ok(out)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_channel_never_receives_guild_management_access() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let mut spoof = setting("proactive", "开", "channel");
    spoof["channel_id"] = "997".into();
    s.run(spoof).await?;
    assert!(s.e.settings.overrides(Scope::Channel(997)).is_empty());
    let mut foreign = slash(
        "长期记忆 添加",
        json!([{"name":"内容","type":3,"value":"越权"}]),
    );
    foreign["guild_id"] = "2".into();
    s.run(foreign).await?;
    assert_eq!(app.memory.count(1)?, 0);
    assert_eq!(app.memory.count(2)?, 0);
    let mut no_context = slash("公告频道 设为", json!([]));
    no_context["application_id"] = Value::Null;
    s.run(no_context).await?;
    assert_eq!(app.db.announce_channel(1)?, None);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn settings_use_real_thread_ancestry_and_fixed_scopes() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let mut area = slash(
        "区域 禁止",
        json!([{"name":"范围","type":3,"value":"category"}]),
    );
    area["channel_id"] = "13".into();
    s.run(area).await?;
    assert_eq!(
        s.e.settings.overrides(Scope::Category(12))["enabled"],
        false
    );
    s.run(slash("区域 允许", json!([]))).await?;
    assert_eq!(s.e.settings.overrides(Scope::Channel(10))["enabled"], true);
    let areas = s.run(slash("区域 查看", json!([]))).await?;
    assert_eq!(
        content(&areas),
        "**它会在哪里回应**\n全服务器：✅ 允许（默认）\n类别「闲聊区」：🚫 禁止\n<#10>：✅ 允许\n（帖子跟着所在频道走；频道的设置优先于类别，类别优先于全服务器）"
    );
    s.run(slash("区域 跟随上级", json!([]))).await?;
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    s.run(setting("bubble", "低", "guild")).await?;
    s.run(setting("dm_memory", "关", "category")).await?;
    assert_eq!(s.e.settings.overrides(Scope::Channel(10))["bubble"], "low");
    assert_eq!(s.e.settings.overrides(Scope::Guild(1))["dm_memory"], false);
    assert!(parse(&setting("links", "all", "guild"), None, None).is_err());
    s.run(setting("dm_memory", "默认", "channel")).await?;
    assert!(s.e.settings.overrides(Scope::Guild(1)).is_empty());
    s.run(slash(
        "档位",
        json!([{"name":"档位","type":3,"value":"话痨"}]),
    ))
    .await?;
    s.run(setting("check_minutes", "0", "channel")).await?;
    assert_eq!(
        s.e.settings.overrides(Scope::Channel(10))["check_minutes"],
        3
    );
    let mut ac = setting("bubble", "", "channel");
    ac["type"] = 4.into();
    ac["data"]["options"][0]["options"][1]["focused"] = true.into();
    assert_eq!(
        s.run(ac).await?["data"]["choices"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert!(content(&s.run(slash("状态", json!([]))).await?).contains("今天本频道"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn persona_form_is_one_shot_and_rechecks_user_scope_and_permissions() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let form = s.run(slash("人设", json!([]))).await?;
    assert_eq!(form["type"], 9);
    let submit = edit(&form, "安静");
    for path in ["/member/permissions", "/member/user/id", "/channel_id"] {
        let mut other = submit.clone();
        *other.pointer_mut(path).unwrap() = "44".into();
        if path == "/member/permissions" {
            *other.pointer_mut(path).unwrap() = "0".into();
        }
        if path == "/member/permissions" {
            assert!(parse(&other, None, None).is_err());
        } else {
            s.run(other).await?;
        }
        assert!(s.e.settings.overrides(Scope::Guild(1)).is_empty());
    }
    s.run(submit).await?;
    s.run(edit(&form, "新内容")).await?;
    assert_eq!(s.e.settings.overrides(Scope::Guild(1))["persona"], "安静");
    let (_, entry) = app.db.last_persona_change(&[Scope::Guild(1)])?.unwrap();
    assert_eq!(entry.by_user, 11);
    assert_eq!(entry.new.as_deref(), Some("安静"));
    let channel = s
        .run(slash(
            "人设",
            json!([{"name":"范围","type":3,"value":"channel"}]),
        ))
        .await?;
    assert_eq!(
        channel["data"]["components"][0]["component"]["value"],
        "安静"
    );
    s.run(edit(&channel, "安静")).await?;
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    let reset = s.run(slash("人设", json!([]))).await?;
    s.run(edit(&reset, "")).await?;
    assert!(s.e.settings.overrides(Scope::Guild(1)).is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn memory_clear_binds_membership_snapshot_and_deadline() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    s.run(slash(
        "长期记忆 添加",
        json!([{"name":"内容","type":3,"value":"  甲   乙 "}]),
    ))
    .await?;
    let m = app.memory.get(-1, 1)?.unwrap();
    assert_eq!((m.text.as_str(), m.origin), ("甲 乙", Some(1)));
    let clear = || slash("长期记忆 清空", json!([]));
    let first = button(&s.run(clear()).await?);
    app.db.join_group(3, -1, NOW + 1.)?;
    assert!(content(&s.run(first).await?).contains("未清空"));
    let stale = button(&s.run(clear()).await?);
    s.now += 60.;
    s.run(stale).await?;
    let confirm = button(&s.run(clear()).await?);
    let mut other = confirm.clone();
    other["member"]["user"]["id"] = "22".into();
    s.run(other).await?;
    assert_eq!(app.memory.count(-1)?, 1);
    let done = s.run(confirm.clone()).await?;
    assert_eq!(done["type"], 7);
    assert_eq!(done["data"]["components"], json!([]));
    assert_eq!(app.memory.count(-1)?, 0);
    app.memory.add(-1, "新记忆", "command", s.now, Some(1))?;
    s.run(confirm).await?;
    assert_eq!(app.memory.count(-1)?, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn interest_blocking_and_long_memory_are_scoped_and_paginated() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    app.db.set_interest(10, "咖啡", "auto", NOW)?;
    let topic = json!([{"name":"话题","type":3,"value":" 咖啡 "}]);
    s.run(slash("兴趣 删除", topic.clone())).await?;
    assert_eq!(app.db.interests(10)?[0].1, "blocked");
    s.run(slash("兴趣 添加", topic.clone())).await?;
    assert_eq!(app.db.interests(10)?[0].1, "manual");
    s.run(slash("兴趣 删除", topic)).await?;
    assert!(app.db.interests(10)?.is_empty());
    for _ in 0..15 {
        app.memory
            .add(1, &"词".repeat(190), "command", NOW, Some(1))?;
    }
    app.memory.add(2, "外服词条", "command", NOW, Some(2))?;
    let first = s.run(slash("长期记忆 查看", json!([]))).await?;
    assert!(content(&first).contains("1 / 2"));
    let second = s.run(button(&first)).await?;
    assert_eq!(second["type"], 7);
    assert!(content(&second).contains("(15)"));
    assert!(!content(&second).contains("外服词条"));
    s.run(slash(
        "长期记忆 删除",
        json!([{"name":"编号","type":4,"value":1}]),
    ))
    .await?;
    s.run(slash("清空记忆", json!([]))).await?;
    assert_eq!(app.memory.count(1)?, 14);
    assert_eq!(app.memory.count(2)?, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn guild_reminders_never_show_or_cancel_dm_private_or_foreign_entries() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let mut ids = Vec::new();
    for (guild, dm, private, text) in [
        (1, false, false, "公开"),
        (1, true, true, "私信"),
        (1, false, true, "私人"),
        (2, false, false, "其他服"),
    ] {
        let rid = app.db.add_reminder(&Reminder {
            id: 0,
            owner_id: 99,
            owner_name: "甲".into(),
            guild_id: guild,
            channel_id: 10,
            dm,
            private,
            targets: vec![],
            text: text.into(),
            say: None,
            due_at: NOW + 300.,
            created_at: NOW,
            status: "set".into(),
        })?;
        ids.push(rid);
    }
    let list = s.run(slash("提醒 查看", json!([]))).await?;
    assert!(content(&list).contains("公开"));
    let mut ac = slash(
        "提醒 取消",
        json!([{"name":"编号","type":4,"value":"","focused":true}]),
    );
    ac["type"] = 4.into();
    assert_eq!(
        s.run(ac).await?["data"]["choices"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for text in ["私信", "私人", "其他服"] {
        assert!(!content(&list).contains(text));
    }
    for (index, no) in ids.into_iter().enumerate() {
        s.run(slash(
            "提醒 取消",
            json!([{"name":"编号","type":4,"value":no}]),
        ))
        .await?;
        assert_eq!(
            app.db.reminder(no)?.unwrap().status == "cancelled",
            index == 0
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn announcements_are_local_text_channels_with_send_rights() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let set = |cid: &str| {
        slash(
            "公告频道 设为",
            json!([{"name":"频道","type":7,"value":cid}]),
        )
    };
    for cid in ["12", "13", "14", "987"] {
        s.run(set(cid)).await?;
        assert_eq!(app.db.announce_channel(1)?, None);
    }
    let mut denied = set("10");
    denied["app_permissions"] = "1024".into();
    s.run(denied).await?;
    assert_eq!(app.db.announce_channel(1)?, None);
    s.run(set("15")).await?;
    assert_eq!(app.db.announce_channel(1)?, Some(15));
    s.run(slash("公告频道 取消", json!([]))).await?;
    assert_eq!(app.db.announce_channel(1)?, None);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn memes_reject_invalid_attachments_and_isolate_servers() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let library = MemeLibrary::new(
        &app.cfg.bot.meme_dir,
        &app.cfg.bot.server_meme_dir,
        app.cfg.engine.image_max_bytes,
    );
    for gid in [1, 2] {
        library.add(gid, "测试", b"GIF89a0123456789").unwrap();
    }
    let mut upload = slash(
        "表情包 上传",
        json!([{"name":"图片","type":11,"value":"17"}]),
    );
    upload["data"]["resolved"] = json!({"attachments":{"17":{"id":"17","filename":"fake.png","size":999999999,"url":"https://cdn.discordapp.com/test"}}});
    assert!(content(&s.run(upload).await?).contains("不超过"));
    assert!(content(&s.run(slash("表情包 查看", json!([]))).await?).contains("测试"));
    s.run(slash(
        "表情包 删除",
        json!([{"name":"名字","type":3,"value":"测试"}]),
    ))
    .await?;
    assert!(library.find(2, "测试").is_some());
    assert!(
        MemeLibrary::new(
            &app.cfg.bot.meme_dir,
            &app.cfg.bot.server_meme_dir,
            app.cfg.engine.image_max_bytes
        )
        .find(1, "测试")
        .is_none()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn status_covers_every_switch_and_explains_what_is_wrong() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let at = NOW - 60.;
    s.e.set_place(10, public("茶室"), "测试服")?;
    app.cards.put(1, 11, "甲", "爱喝茶", "user", at)?;
    app.memory.add(1, "周五开黑", "user", at, None)?;
    app.db.set_announce_channel(1, Some(10))?;
    let day = dsbot::engine::budget::Budget::new(&app.db, &app.cfg)?.day(NOW)?;
    for (kind, outcome, cost) in [
        ("mention", "reply", 0.5),
        ("mention", "recited", 0.1),
        ("proactive", "pass", 0.),
        ("search", "search", 0.),
        ("image", "image", 0.),
        ("link", "link", 0.),
    ] {
        app.db.record_usage(&UsageRecord {
            ts: at,
            day: &day,
            guild_id: 1,
            channel_id: 10,
            kind,
            outcome,
            tokens: Usage {
                hit: 90,
                miss: 10,
                ..Default::default()
            },
            cost,
        })?;
    }
    let first = s.run(slash("状态", json!([]))).await?;
    let text = content(&first);
    for part in [
        "**<#10> 的状态**",
        "（时区 Asia/Taipei，在 config.toml 的 timezone 改",
        "档位：普通",
        "主动的节奏：平时每 5～8 分钟看一眼，聊起来就跟着（主动发言没开，现在用不上）",
        "上次发言：还没说过",
        "冒泡：关",
        "发图：开 · 表情包库 0 张（本服务器 0、通用 0）· 上网找图：关",
        "人设卡：开 · 这个服务器有 1 张",
        "长期记忆：开 · 1 / 300 条",
        "更新公告：发到 <#10>",
        "点歌：没启用",
        "今天本频道：调用 4 次（说话 1、表情 0、沉默 1、出错 0、照念人设卡被拦下 1）",
        "缓存命中率 90%",
    ] {
        assert!(text.contains(part), "缺少「{part}」：\n{text}");
    }
    assert!(!text.contains("🔒 私密频道"));

    // 关掉区域、打开冒泡和主动、花超预算：都要说出来。
    s.run(slash("区域 禁止", json!([]))).await?;
    let warned = s.run(setting("proactive", "开", "channel")).await?;
    assert!(content(&warned).contains("这个频道不在允许的区域，它不会说话"));
    let bubble = s.run(setting("bubble", "中", "channel")).await?;
    assert!(content(&bubble).contains("冒泡：中 · 安静"), "{bubble}");
    s.e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(0.5))
        .unwrap();
    let mut private = public("密室");
    private.public = false;
    s.e.set_place(10, private, "测试服")?;
    let shared = s.run(setting("share_memory", "开", "guild")).await?;
    assert!(content(&shared).contains("🔒 这是私密频道，这里的内容不会分享出去"));
    let second = s.run(slash("状态", json!([]))).await?;
    let text = content(&second);
    for part in [
        "🚫 这里不在允许的区域（来自本频道）",
        "冒泡：中",
        "🔒 私密频道：这里聊的不会被自动整理",
        "⚠️ 今天已超预算",
    ] {
        assert!(text.contains(part), "缺少「{part}」：\n{text}");
    }
    assert!(text.chars().count() < 6000);
    Ok(())
}

fn public(name: &str) -> ChannelPlace {
    ChannelPlace {
        guild_id: 1,
        name: name.into(),
        public: true,
        ..Default::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn lists_show_totals_limits_and_what_is_switched_off() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.memory_max_entries = 2;
    for text in ["甲事", "乙事", "丙事"] {
        app.memory.add(1, text, "command", NOW, Some(1))?;
    }
    let mut s = app.session()?;
    let list = s.run(slash("长期记忆 查看", json!([]))).await?;
    assert_eq!(
        content(&list),
        "**长期记忆**（3 / 2 条）\n⚠️ 超过上限了：删到 1 条以内才能再记新的。整理记忆时它会合并、删掉旧的，也可以在这里删几条。\n(1) 甲事\n(2) 乙事\n(3) 丙事"
    );
    let add = json!([{"name":"内容","type":3,"value":"丁事"}]);
    let full = s.run(slash("长期记忆 添加", add)).await?;
    assert_eq!(
        content(&full),
        "已经记满了（现在 3 条，最多 2 条）：先删掉 2 条才能再记。"
    );
    let no = json!([{"name":"编号","type":4,"value":2}]);
    let gone = s.run(slash("长期记忆 删除", no.clone())).await?;
    assert_eq!(content(&gone), "已删掉第 2 条：乙事");
    let again = s.run(slash("长期记忆 删除", no)).await?;
    assert!(content(&again).starts_with("没有第 2 条"));
    s.run(setting("long_memory", "关", "guild")).await?;
    let list = s.run(slash("长期记忆 查看", json!([]))).await?;
    assert!(content(&list).ends_with(
        "⚠️ 这个服务器关掉了长期记忆：`/dsadmin 设置 参数:长期记忆 值:开 范围:全服务器` 打开"
    ));

    let memes = s.run(slash("表情包 查看", json!([]))).await?;
    let text = content(&memes);
    assert!(text.starts_with(
        "**表情包库**（本服务器 0 张 · 通用 0 张）\n本服务器：还没有（用 `/dsadmin 表情包 上传` 加）"
    ));
    assert!(!text.contains("关掉了发图"));
    s.run(setting("images", "关", "guild")).await?;
    let memes = s.run(slash("表情包 查看", json!([]))).await?;
    assert!(content(&memes).contains("⚠️ 这个服务器关掉了发图"));

    let none = s.run(slash("提醒 查看", json!([]))).await?;
    assert!(
        content(&none)
            .starts_with("**这个服务器的提醒**（0 / 30 条；只列到点在频道里说的）\n现在没有。")
    );
    app.db.add_reminder(&Reminder {
        id: 0,
        owner_id: 11,
        owner_name: "甲*".into(),
        guild_id: 1,
        channel_id: 10,
        dm: false,
        private: false,
        targets: vec![(12, "乙".into())],
        text: "出门".into(),
        say: None,
        due_at: NOW + 600.,
        created_at: NOW,
        status: "set".into(),
    })?;
    let one = s.run(slash("提醒 查看", json!([]))).await?;
    let text = content(&one);
    assert!(text.contains("（1 / 30 条；"), "{text}");
    assert!(
        text.contains(" · <#10> · 甲\\* 设的 · 提醒乙：出门\n取消某一条："),
        "{text}"
    );

    let topic = json!([{"name":"话题","type":3,"value":"显卡 价格"}]);
    let added = s.run(slash("兴趣 添加", topic)).await?;
    assert!(
        content(&added).starts_with("已加上：「显卡 价格」。\n⚠️ 这个频道没开冒泡，现在用不上")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn settings_say_what_they_do_and_which_level_decides() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let range = |scope: &str| json!([{"name":"范围","type":3,"value":scope}]);
    let area = s.run(slash("区域 禁止", range("category"))).await?;
    assert_eq!(
        content(&area),
        "本类别：已设为「禁止」。\n现在这个频道：不回应（来自所在类别）"
    );
    let all = s.run(slash("区域 禁止", range("guild"))).await?;
    assert!(content(&all).ends_with(
        "现在是白名单模式：在要用的频道里执行 `/dsadmin 区域 允许`（或选“本类别”放开整个区）。"
    ));
    let set = s.run(setting("proactive", "开", "guild")).await?;
    let text = content(&set);
    let help = dsbot::config::spec("proactive").unwrap().help;
    assert!(
        text.starts_with(&format!(
            "全服务器：「主动发言」= 开\n（{help}）\n现在这个频道：开（来自本服务器）\n⚠️ 但这个频道不在允许的区域"
        )),
        "{text}"
    );
    let reset = s.run(setting("proactive", "默认", "guild")).await?;
    assert_eq!(
        content(&reset),
        "全服务器：「主动发言」已恢复默认。\n现在这个频道：关（来自默认）"
    );
    // 只看全服务器这一级的、刚在本频道设的，不用说这个频道现在是什么。
    for (key, scope) in [("dm", "guild"), ("images", "channel")] {
        let out = s.run(setting(key, "关", scope)).await?;
        assert!(!content(&out).contains("现在这个频道"), "{out}");
    }
    let back = s.run(setting("images", "默认", "channel")).await?;
    assert!(content(&back).ends_with("现在这个频道：开（来自默认）"));

    let form = s.run(slash("人设", range("channel"))).await?;
    let about = &form["data"]["components"][0]["description"];
    assert!(about.as_str().unwrap().chars().count() <= 100);
    let saved = s.run(edit(&form, "只说短句")).await?;
    assert_eq!(
        content(&saved),
        "本频道：人设已更新，下一轮对话生效。\n改动比较大的话，可以用 `/dsadmin 清空记忆` 让它不受之前说话风格的影响。"
    );
    let unset = s.run(slash("公告频道 取消", json!([]))).await?;
    assert_eq!(
        content(&unset),
        "这个服务器本来就没设公告频道，不收更新公告。"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn ce_check_number_from_reminder_list() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let mut ids = Vec::new();
    for (after, what) in [(600., "晚一点"), (300., "早一点")] {
        ids.push(app.db.add_reminder(&Reminder {
            id: 0,
            owner_id: 11,
            owner_name: "甲".into(),
            guild_id: 1,
            channel_id: 10,
            dm: false,
            private: false,
            targets: vec![(12, "乙".into())],
            text: what.into(),
            say: None,
            due_at: NOW + after,
            created_at: NOW,
            status: "set".into(),
        })?);
    }
    let list = s.run(slash("提醒 查看", json!([]))).await?;
    let first = content(&list)
        .lines()
        .find(|line| line.contains("早一点"))
        .unwrap()
        .to_string();
    let number: i64 = first
        .split_once('(')
        .unwrap()
        .1
        .split_once(')')
        .unwrap()
        .0
        .parse()
        .unwrap();
    assert_eq!(number, ids[1]);
    let mut ac = slash(
        "提醒 取消",
        json!([{"name":"编号","type":4,"value":"","focused":true}]),
    );
    ac["type"] = 4.into();
    let choices = s.run(ac).await?;
    for (index, id) in ids.iter().rev().enumerate() {
        let choice = &choices["data"]["choices"][index];
        assert_eq!(choice["value"], *id);
        assert!(
            choice["name"]
                .as_str()
                .unwrap()
                .starts_with(&format!("({id}) "))
        );
    }
    let reply = s
        .run(slash(
            "提醒 取消",
            json!([{"name":"编号","type":4,"value":number}]),
        ))
        .await?;
    assert!(content(&reply).contains(&format!("({number}) ")));
    assert_eq!(
        app.db.reminder(ids[0])?.unwrap().status,
        "set",
        "{first} -> {}",
        content(&reply)
    );
    assert_eq!(app.db.reminder(ids[1])?.unwrap().status, "cancelled");
    Ok(())
}
