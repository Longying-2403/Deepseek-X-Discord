//! /dsowner 面板：花费、参数、服务器组、连通频道、删除人设卡。照着面板上的字去点。
use dsbot::{
    config::{AppConfig, Level, SPECS},
    discord::{
        commands::{Context, parse},
        owner::Owner,
    },
    engine::{Engine, Failure, Step, budget::Budget},
    models::{ChannelInfo, Completion, IncomingMessage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store, usage::UsageRecord},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[path = "panel/session.rs"]
mod session;
#[path = "panel/support.rs"]
mod support;
use session::{Panel, Screen};

type Test = rusqlite::Result<()>;
const T: f64 = 1_800_000_000.;

struct App {
    db: Store,
    cfg: AppConfig,
    cards: CardStore,
    memory: MemoryStore,
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cfg: AppConfig::default(),
            cards: CardStore::in_memory()?,
            memory: MemoryStore::in_memory()?,
        })
    }
    fn session(&self) -> rusqlite::Result<Session<'_>> {
        let e = Engine::new(&self.db, &self.cfg, Some(42))?;
        Ok(Session {
            app: self,
            e: e.with_memory(&self.cards, &self.memory, T)?,
            owner: Owner::default(),
            guilds: guilds(),
            user: 42,
            guild: 1,
            channel: 100,
            now: T,
            id: 0,
            screen: Screen::default(),
        })
    }
}

/// 三个服务器，各有一个公开的文字频道。1 是控制服务器。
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

/// 主人开着的面板。
struct Session<'a> {
    app: &'a App,
    e: Engine<'a>,
    owner: Owner,
    guilds: BTreeMap<u64, Value>,
    user: u64,
    guild: u64,
    channel: u64,
    now: f64,
    id: u64,
    screen: Screen,
}
impl Session<'_> {
    fn open(&mut self) -> &mut Self {
        self.act(2, json!({"name":"dsowner"}));
        assert_eq!(self.screen.shown["type"], 4);
        self
    }
    /// 选到最后一步，停在确认页。
    fn link(&mut self, from: (&str, &str), to: (&str, &str)) -> &mut Self {
        self.open().click("连通频道").click("连通频道");
        self.choose(from.0).choose(from.1).choose(to.0).choose(to.1)
    }
    fn unlink(&mut self, label: &str) -> &mut Self {
        self.open().click("连通频道").click("断开").choose(label)
    }
    fn join(&mut self, from: &str, to: &str) -> &mut Self {
        self.open().click("服务器组").click("连起来");
        self.choose(from).choose(to)
    }
    /// 按钮的编号，留着以后再按。
    fn id_of(&self, name: &str) -> String {
        let button = support::button(&self.screen.shown, name);
        button["custom_id"].as_str().unwrap().to_owned()
    }
    fn press(&mut self, id: &str) -> &mut Self {
        self.act(3, support::press(id))
    }
    fn own(&self, scope: Scope, key: &str) -> Value {
        let own = self.e.settings.overrides(scope);
        own.get(key).cloned().unwrap_or_default()
    }
}
impl Panel for Session<'_> {
    fn screen(&self) -> &Screen {
        &self.screen
    }
    fn screen_mut(&mut self) -> &mut Screen {
        &mut self.screen
    }
    fn send(&mut self, kind: u64, data: Value) -> Value {
        self.id += 1;
        let event = json!({"id":self.id.to_string(),"type":kind,"guild_id":self.guild.to_string(),
            "channel_id":self.channel.to_string(),"data":data,
            "member":{"user":{"id":self.user.to_string(),"username":"主人"},"permissions":"0"}});
        // 解析那一步在别处测，这里只看面板自己认不认人。
        let i = parse(&event, Some(self.user), Some(self.guild)).expect("有效交互");
        let ctx = Context {
            db: &self.app.db,
            cfg: &self.app.cfg,
            owner: Some(42),
            guilds: None,
            now: self.now,
        };
        let out = (self.owner)
            .handle(&i, &mut self.e, &ctx, &self.guilds)
            .unwrap();
        if out["data"]["content"].is_string() {
            assert_eq!(out["data"]["flags"], 64);
        } else {
            support::check(&out);
        }
        out
    }
}

fn message(id: u64, channel: u64, guild: u64, text: &str) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        channel_id: channel,
        guild_id: guild,
        author_id: 11,
        author_name: "甲".into(),
        text: text.into(),
        mentions_bot: true,
        ..Default::default()
    }
}

#[test]
fn the_guide_lists_what_is_on_the_panel() -> Test {
    let app = App::new()?;
    support::check_guide("/dsowner", &app.session()?.open().screen.shown);
    Ok(())
}

#[test]
fn every_button_and_option_answers_within_discords_limits() -> Test {
    let app = App::new()?;
    for n in 0..40 {
        app.memory
            .add(1, &format!("花园的事 {n}"), "command", T, Some(1))?;
        app.cards.put(n % 3 + 1, n, "名字", "卡", "manual", T)?;
    }
    let mut s = app.session()?;
    for id in 4..=30 {
        let name = format!("第{id}个 *模拟* 服务器{}", "长".repeat(50));
        s.guilds.insert(id, json!({"id":id,"name":name}));
    }
    let channels = (0..25).map(
        |n| json!({"id":4000+n,"name":format!("频道_{n}"),"type":0,"permission_overwrites":[]}),
    );
    let big = s.guilds.get_mut(&4).unwrap();
    big["roles"] = json!([{"id":4,"permissions":"1024"}]);
    big["channels"] = channels.collect();
    app.db
        .link_channels((300, 3, "门口"), (200, 2, "聊天"), T)
        .unwrap();
    app.db.join_group(2, -1, T)?;
    app.db.join_group(3, -1, T)?;
    s.open();
    // 公告那几页在 discord_runtime 里测。组和连通跟选了哪个服务器无关，只从全局默认点一遍。
    let pressed = s.crawl(|id| {
        let own = ["home", "go", "mine", "more", "put", "ask"];
        let mut parts = id.split(':').skip(1);
        let (code, verb) = (parts.next().unwrap(), parts.next().unwrap());
        let ours = code == "all" || code == "4" && own.contains(&verb);
        id.starts_with("news:") || verb == "yes" || !ours
    });
    let verbs: Vec<_> = pressed
        .iter()
        .map(|id| id.split(':').nth(2).unwrap())
        .collect();
    for verb in [
        "home",
        "go",
        "cost",
        "cost-pick",
        "mine",
        "more",
        "put",
        "ask",
        "news",
        "groups",
        "join",
        "join-pick",
        "leave",
        "leave-pick",
        "links",
        "side",
        "side-pick",
        "room",
        "room-pick",
        "unlink",
        "unlink-pick",
        "card",
    ] {
        assert!(verbs.contains(&verb), "没有点到 {verb}");
    }
    Ok(())
}

#[test]
fn outsiders_and_forged_buttons_change_nothing() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open().choose("允许回应");
    let off = s.id_of("关");
    s.user = 88;
    let out = s.send(3, support::press(&off));
    assert!(
        out["data"]["content"]
            .as_str()
            .unwrap()
            .contains("仅限 Bot 主人")
    );
    let out = s.send(2, json!({"name":"dsowner"}));
    assert!(!out.to_string().contains("花了"));
    s.user = 42;
    for id in [
        "p8owner:all:put:enabled",
        "p8owner:all:put:persona:x",
        "p8owner:all:put:胡说:1",
        "p8owner:1:put:global_daily_budget_usd:9",
        "p8owner:1:ask:global_daily_budget_usd",
        "p8owner:all:ask:enabled",
        "p8owner:all:wipe",
        "p8owner:overview:2",
        "p8owner:yes:7",
        "p8owner:all",
    ] {
        let out = s.send(3, support::press(id));
        let text = out["data"]["content"].as_str().unwrap_or_default();
        assert!(text.contains("失效"), "{id} → {out}");
    }
    let stray = json!({"custom_id":"p8owner:all:put:enabled:off","components":[]});
    assert!(s.send(5, stray)["data"]["content"].is_string());
    for scope in [Scope::Global, Scope::Guild(1)] {
        assert!(s.e.settings.overrides(scope).is_empty());
    }
    Ok(())
}

/// 主人能改的每一项都在选单里，写着现在的值，点开有说明。
#[test]
fn the_menus_list_every_setting_with_its_current_value() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    for place in ["全局默认", "花园"] {
        s.open().choose(&format!("改哪里：{place}"));
        let home = s.screen.shown.clone();
        for spec in SPECS {
            let found: Vec<_> = support::options(&home)
                .into_iter()
                .filter(|(_, o)| o["value"] == spec.key)
                .map(|(id, o)| (id.to_owned(), o["label"].as_str().unwrap().to_owned()))
                .collect();
            let hidden = matches!(spec.key, "persona" | "bubble")
                || place == "花园" && spec.key == "global_daily_budget_usd";
            if hidden {
                assert!(found.is_empty(), "{}", spec.label);
                continue;
            }
            let [(id, label)] = &found[..] else {
                panic!("选单里没有 {}", spec.label)
            };
            assert_eq!(id.ends_with(":mine"), spec.level == Level::Owner);
            assert!(label.starts_with(&format!("{}：", spec.label)), "{label}");
            s.screen.shown = home.clone();
            s.choose(label);
            let help: String = spec.help.chars().take(12).collect();
            s.sees(&help);
            s.sees(if place == "花园" {
                "（跟着全局默认"
            } else {
                "（默认"
            });
        }
    }
    Ok(())
}

#[test]
fn settings_change_only_the_place_that_is_picked() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let (whole, garden) = (Scope::Global, Scope::Guild(1));
    s.open().sees("一共花了 **$0.0000**，全局上限 $3");
    s.open().choose("改哪里：花园").choose("每日预算美元");
    s.sees("现在：**1**（跟着全局默认，能填 0～1000）");
    s.click("填个数字").submit("4.5");
    assert_eq!(s.notice(), "✅ 花园：「每日预算美元」改成了「4.5」");
    s.sees("现在：**4.5**（这个服务器单独设的，能填 0～1000）");
    s.click("填个数字").submit("-1");
    assert!(
        s.notice()
            .starts_with("⚠️ 没改：「每日预算美元」不能小于 0")
    );
    assert_eq!(s.own(garden, "daily_budget_usd"), 4.5);
    assert!(s.own(whole, "daily_budget_usd").is_null());
    // 改全局默认的时候，写明哪些服务器单独设过、不跟着变。
    s.open().choose("每日预算美元：1");
    s.sees("单独设过、不跟着变的服务器：花园（4.5）");
    // 蓝色的是现在用的那个：没设过是「默认」，设过是「填个数字」。
    let blue = |s: &Session<'_>| {
        let all = support::buttons(&s.screen.shown);
        let blue = all.iter().filter(|b| b.2["style"] == 1);
        blue.map(|b| b.1.to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(blue(&s), ["默认（1）"]);
    s.click("填个数字").submit("2");
    assert_eq!(s.own(whole, "daily_budget_usd"), 2.);
    assert_eq!(blue(&s), ["填个数字"]);
    s.click("默认（1）");
    assert_eq!(
        s.notice(),
        "✅ 全局默认：「每日预算美元」不单独设了，现在是「1」"
    );
    assert!(s.own(whole, "daily_budget_usd").is_null());
    s.open().choose("改哪里：花园").choose("每日预算美元：4.5");
    assert!(
        !s.text().contains("不跟着变的服务器"),
        "只改这一个，和别的没关系"
    );
    s.click("填个数字").submit("默认");
    assert!(s.own(garden, "daily_budget_usd").is_null());

    // 几档的直接点；开关也是。管理员那一级的写明频道单独设过的优先。
    s.open().choose("点名回复思考").click("低");
    assert_eq!(s.own(whole, "mention_thinking"), "low");
    assert_eq!(s.notice(), "✅ 全局默认：「点名回复思考」改成了「低」");
    s.sees("现在：**低**（你设的）");
    support::button(&s.screen.shown, "默认（关）");
    assert_eq!(support::button(&s.screen.shown, "低")["style"], 1);
    s.open().choose("改哪里：天空").choose("允许回应：开");
    s.sees("-# 类别、频道单独设过的，以它们为准");
    s.click("关");
    assert_eq!(s.own(Scope::Guild(2), "enabled"), false);
    assert!(s.own(whole, "enabled").is_null() && s.own(garden, "enabled").is_null());
    s.click("跟着全局默认（开）");
    assert!(s.own(Scope::Guild(2), "enabled").is_null());
    s.open().choose("别名").click("修改").submit("小D,DS");
    assert_eq!(s.own(whole, "aliases"), "小D,DS");
    s.sees("现在：**小D,DS**（你设的）");
    Ok(())
}

#[test]
fn unavailable_and_out_of_scope_guilds_cannot_be_modified() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.guilds.get_mut(&2).unwrap()["unavailable"] = true.into();
    s.open();
    let labels: Vec<_> = (support::options(&s.screen.shown).iter())
        .map(|(_, o)| o["label"].as_str().unwrap().to_owned())
        .collect();
    assert!(!labels.iter().any(|l| l.contains("天空")));
    for gid in [2, 88] {
        s.press(&format!("p8owner:{gid}:put:enabled:off"));
        assert!(s.notice().contains("那个服务器现在看不到了"));
        assert!(s.own(Scope::Guild(gid), "enabled").is_null());
        s.act(3, support::pick("p8owner:all:go", &gid.to_string()));
        assert!(s.notice().contains("那个服务器现在看不到了"));
        s.act(
            3,
            support::pick("p8owner:all:join-pick:0:1", &gid.to_string()),
        );
        assert!(s.notice().contains("⚠️ 只能连接当前可用的服务器"));
        let far = (gid * 100).to_string();
        s.act(3, support::pick("p8owner:all:room-pick:0:1:100", &far));
        assert!(s.notice().starts_with("⚠️ 没连成："), "{}", s.notice());
    }
    assert!(app.db.groups()?.is_empty() && app.db.syncs()?.is_empty());
    Ok(())
}

#[test]
fn card_erasure_is_bound_to_user_guild_channel_and_one_time_confirmation() -> Test {
    let app = App::new()?;
    for (scope, user) in [(1, 9), (2, 9), (2, 11)] {
        app.cards
            .put(scope, user, "名字", "卡片秘密", "manual", T)?;
    }
    let note = app.memory.dm_add(9, "记忆秘密", true, "manual", T)?;
    let mut s = app.session()?;
    s.open().click("删除人设卡").submit("胡说");
    assert!(s.notice().contains("用户 ID 是一串数字"));
    s.click("删除人设卡").submit(" 9 ");
    s.sees("永久删除用户 9 在所有服务器的 2 张人设卡");
    assert!(!s.screen.shown.to_string().contains("秘密"));
    let sure = s.id_of("确认删除");
    // 换个人、换个服务器、换个频道按都不算，按钮也不会因此作废。
    s.user = 10;
    assert!(s.send(3, support::press(&sure))["data"]["content"].is_string());
    s.user = 42;
    for (guild, channel) in [(2, 100), (1, 200)] {
        (s.guild, s.channel) = (guild, channel);
        s.press(&sure);
        assert!(s.notice().contains("没有动"));
    }
    (s.guild, s.channel) = (1, 100);
    s.now += 121.;
    s.press(&sure);
    assert!(s.notice().contains("超过 2 分钟没确认"));
    assert!(app.cards.get(1, 9)?.is_some() && app.memory.dm_get(9, note)?.is_some());

    // 看过以后又变了：不删。
    s.click("删除人设卡").submit("9");
    let newer = app.memory.dm_add(9, "新记忆", false, "manual", s.now)?;
    s.click("确认删除");
    assert!(s.notice().contains("刚刚变过"));
    assert!(app.memory.dm_get(9, newer)?.is_some());

    s.click("删除人设卡").submit("9");
    let sure = s.id_of("确认删除");
    s.press(&sure);
    assert!(s.notice().starts_with("✅ 已删除用户 9 的 2 张人设卡"));
    assert!(!s.screen.shown.to_string().contains("秘密"));
    assert!(app.cards.get(1, 9)?.is_none() && app.cards.get(2, 9)?.is_none());
    assert!(app.memory.dm_get(9, note)?.is_none());
    assert!(app.cards.get(2, 11)?.is_some());
    let fresh = app
        .memory
        .dm_add(9, "新记忆", false, "manual", s.now + 1.)?;
    s.press(&sure);
    assert!(s.notice().contains("已经点过一次了"));
    assert!(app.memory.dm_get(9, fresh)?.is_some());
    Ok(())
}

#[test]
fn groups_recheck_membership_before_link_and_leave() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    // 已经选好的那个不再列出来。
    s.open().click("服务器组").click("连起来").choose("花园");
    let left: Vec<_> = (support::options(&s.screen.shown).iter())
        .map(|(_, o)| o["label"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(left, ["公园", "天空"]);
    s.join("花园", "天空");
    let stale = s.id_of("确认连起来");
    assert!(app.db.groups()?.is_empty());
    s.join("公园", "天空").click("确认连起来");
    assert!(app.db.group_of(2)?.is_some());
    s.sees("组 1：天空（2）、公园（3）");
    s.press(&stale);
    assert!(s.notice().contains("刚刚变过"));
    assert!(app.db.group_of(1)?.is_none());
    // 取消就什么都不动，回到服务器组那一页。
    s.click("退出").choose("公园 · 组 1").click("‹ 取消，返回");
    s.sees("组 1：天空（2）、公园（3）");
    assert!(app.db.group_of(3)?.is_some());
    s.click("退出").choose("公园 · 组 1").click("确认退出");
    assert!(app.db.groups()?.is_empty());
    assert!(
        !support::buttons(&s.screen.shown)
            .iter()
            .any(|b| b.1 == "退出")
    );
    Ok(())
}

/// 组里有 bot 看不到的服务器，就不往里加：那边会怎样没法写清楚。
#[test]
fn a_group_with_an_unreachable_server_takes_no_one_in() -> Test {
    let app = App::new()?;
    app.db.join_group(2, -1, T)?;
    app.db.join_group(77, -1, T)?;
    let mut s = app.session()?;
    s.join("花园", "天空 · 组 1");
    assert_eq!(s.notice(), "⚠️ 该组有不可用的服务器，请先检查服务器组。");
    assert!(app.db.group_of(1)?.is_none());
    Ok(())
}

/// 上次退出组时写不进磁盘，停在一半。再打开选一次，就接着做完。
#[test]
fn a_departure_that_stopped_halfway_is_finished_by_the_next_choice() -> Test {
    let app = App::new()?;
    app.memory.add(2, "一起记的", "command", T, None)?;
    let mut s = app.session()?;
    for (from, to) in [("花园", "天空"), ("公园", "天空 · 组 1")] {
        s.join(from, to).click("确认连起来");
    }
    let disk = app.memory.connection();
    disk.execute_batch(
        "CREATE TEMP TRIGGER full BEFORE INSERT ON memories
         WHEN NEW.guild_id = 3 BEGIN SELECT RAISE(ABORT, 'full'); END",
    )?;
    assert!(s.e.unlink_guild(3, T).is_err());
    assert_eq!(app.db.leaving()?.len(), 1);
    disk.execute_batch("DROP TRIGGER full")?;
    s.open()
        .click("服务器组")
        .click("退出")
        .choose("花园 · 组 1");
    s.sees("让花园（1）退出组 1？");
    assert!(app.db.leaving()?.is_empty());
    assert_eq!((app.db.group_of(3)?, app.memory.count(3)?), (None, 1));
    Ok(())
}

/// bot 已经不在的服务器也能退出组。
#[test]
fn a_server_the_bot_left_can_still_leave_its_group() -> Test {
    let app = App::new()?;
    app.db.join_group(2, -1, T)?;
    app.db.join_group(77, -1, T)?;
    let mut s = app.session()?;
    s.open()
        .click("服务器组")
        .click("退出")
        .choose("77 · 组 1")
        .click("确认退出");
    assert!(
        s.notice().starts_with("✅ 77已经退出组 1"),
        "{}",
        s.notice()
    );
    assert!(app.db.groups()?.is_empty());
    Ok(())
}

#[test]
fn links_recheck_public_status_and_disconnect_missing_channels() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let private = |s: &mut Session<'_>, on: bool| {
        s.guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = on.into();
    };
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    private(&mut s, true);
    s.click("确认连通");
    assert!(s.notice().contains("刚刚变过"));
    assert!(app.db.syncs()?.is_empty() && s.owner.take_notices().is_empty());
    // 私密频道不列出来。
    s.open()
        .click("连通频道")
        .click("连通频道")
        .choose("花园 · 0 个");
    s.sees("这个服务器没有能连通的频道");
    private(&mut s, false);
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    let sure = s.id_of("确认连通");
    s.press(&sure);
    assert!(app.db.sync_of(200)?.is_some());
    // 要写明和哪个服务器的哪个频道共用。
    let notices = s.owner.take_notices();
    assert_eq!(notices.len(), 2);
    for (cid, _, text) in &notices {
        let named = text.contains("和「天空」#聊天连通了");
        assert_eq!(named, *cid == 100, "{text}");
    }
    s.press(&sure);
    assert!(s.owner.take_notices().is_empty());
    // 频道看不到了也能断开，名字用连的时候记下的。
    s.guilds.remove(&1);
    s.unlink("「别的服务器」#聊天");
    let preview = s.text();
    s.click("确认断开");
    for text in [preview, s.text()] {
        assert!(text.contains("「别的服务器」#聊天"), "{text}");
        assert!(text.contains("找不到该文字频道或服务器不可用"), "{text}");
    }
    assert!(app.db.syncs()?.is_empty());
    let names: Vec<_> = support::buttons(&s.screen.shown)
        .iter()
        .map(|b| b.1)
        .collect();
    assert_eq!(names, ["‹ 返回", "连通频道"], "没有能断开的了");
    let notices = s.owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 200);
    assert!(notices[0].2.contains("不再连通了"), "{notices:?}");
    Ok(())
}

#[test]
fn joining_a_group_warns_about_limits_and_reports_what_moved() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.memory_max_entries = 2;
    app.cfg.bot.shared_cards = false;
    app.memory.add(2, "天空的事", "command", T, Some(2))?;
    for text in ["花园一", "花园二"] {
        app.memory.add(1, text, "command", T, Some(1))?;
    }
    app.cards.put(1, 9, "名字", "卡", "manual", T)?;
    let mut s = app.session()?;
    s.open().click("服务器组");
    s.sees("还没有。把两个服务器连起来以后，它们共用人设卡和长期记忆");
    s.join("花园", "天空");
    for part in [
        "把花园（1）和天空（2）连成一组？",
        "新加 2 条（一模一样的不重复记），一共 3 条，超过上限 2 条：⚠️ 删到 1 条以内之前不会记新的",
        "最好先备份 `data/` 文件夹再连",
    ] {
        s.sees(part);
    }
    s.click("确认连起来");
    for part in [
        "✅ 已把花园（1）连进组 1，现在组里有：天空（2）、花园（1）。",
        "长期记忆并进来 2 条，组里现在 3 条；人设卡搬过去 1 张。",
        "⚠️ 长期记忆超过上限 2 条了：删到 1 条以内之前不会记新的。",
        "组 1：天空（2）、花园（1） · 共用人设卡 1 张、长期记忆 3 条",
    ] {
        s.sees(part);
    }
    s.click("退出").choose("花园 · 组 1");
    s.sees("花园（1）会带走一份组里现在的长期记忆（3 条）");
    s.sees("组里只剩天空（2）：组就散了");
    s.click("确认退出");
    s.sees("花园（1）已经退出组 1，带走了");
    s.sees("组里只剩天空（2），组散了");
    Ok(())
}

#[test]
fn linking_channels_explains_costs_and_names_where_no_notice_went() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    // bot 在「天空」的那个频道里不能发言。
    let me = json!([{"user":{"id":"999"},"roles":[]}]);
    s.guilds.get_mut(&2).unwrap()["members"] = me;
    s.e.settings
        .set(Scope::Channel(200), "enabled", &json!("关"))
        .unwrap();
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    for part in [
        "把「花园」#聊天和「天空」#聊天连通？",
        "费用会比各聊各的高一些。还没备份过的话，最好先备份 `data/` 文件夹。",
        "⚠️ 「天空」#聊天没开“允许回应”，bot 目前不会处理那里的新消息",
    ] {
        s.sees(part);
    }
    assert!(!s.text().contains("「花园」#聊天没开"));
    assert!(!s.text().contains("没有查看频道的权限"));
    s.click("确认连通");
    assert!(
        s.notice()
            .ends_with("⚠️ 在「天空」#聊天没发说明（那里没开“允许回应”）。请手动告知频道成员。"),
        "{}",
        s.notice()
    );
    let notices = s.owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].0, notices[0].1.as_str()),
        (100, "「花园」#聊天")
    );

    // 加进已经有的组：选组里的任意一个。连着的频道标出来是哪一组。
    s.link(("公园", "#门口"), ("花园", "#聊天 · 连通组 1"));
    s.sees("把「公园」#门口加进连通组 1（");
    s.sees("「天空」#聊天没开“允许回应”");
    s.sees("「公园」#门口也会看到组里已经共用的记录");
    s.click("‹ 取消，返回");

    s.guilds.get_mut(&1).unwrap()["channels"][0]["nsfw"] = true.into();
    s.open().click("连通频道");
    s.sees("「天空」#聊天、「花园」#聊天（⚠️ 现在不是公开频道：连通暂停）");
    s.click("断开").choose("「天空」#聊天");
    s.sees("让「天空」#聊天断开连通组 1？");
    s.sees("组里只剩「花园」#聊天：组就散了");
    s.click("确认断开");
    let done =
        "✅ 连通组 1 散了，共用的记录删掉了。「天空」#聊天、「花园」#聊天拿回了自己那部分聊天。";
    assert!(s.notice().starts_with(done), "{}", s.notice());
    Ok(())
}

/// 选频道的单子和 Discord 左边的顺序一样，只有公开的文字频道和公告频道。
#[test]
fn channels_are_listed_like_in_the_sidebar() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let open = json!([]);
    s.guilds.get_mut(&1).unwrap()["channels"] = json!([
        {"id":21,"type":0,"name":"乙","position":2,"parent_id":"9","permission_overwrites":open},
        {"id":22,"type":0,"name":"甲","position":1,"parent_id":"9","permission_overwrites":open},
        {"id":23,"type":5,"name":"公告","position":1,"parent_id":"8","permission_overwrites":open},
        {"id":24,"type":0,"name":"大厅","position":5,"permission_overwrites":open},
        {"id":25,"type":2,"name":"语音","position":0,"permission_overwrites":open},
        {"id":26,"type":0,"name":"私密","position":0,"permission_overwrites":[{"id":"1","type":0,"deny":"1024","allow":"0"}]},
        {"id":9,"type":4,"name":"闲聊区","position":2},
        {"id":8,"type":4,"name":"重要","position":1},
    ]);
    s.open()
        .click("连通频道")
        .click("连通频道")
        .choose("花园 · 4 个能连的频道");
    let names: Vec<_> = (support::options(&s.screen.shown).iter())
        .map(|(_, o)| o["label"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["#大厅", "#公告", "#甲", "#乙"]);
    // 选好的那个不再列出来，不能自己和自己连。
    s.choose("#大厅");
    s.sees("「花园」#大厅和哪个频道连通？");
    s.choose("花园");
    assert_eq!(support::options(&s.screen.shown).len(), 3);
    s.choose("#公告");
    s.sees("把「花园」#大厅和「花园」#公告连通？");
    Ok(())
}

#[test]
fn a_read_only_channel_can_be_linked_but_is_told_apart() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.guilds.get_mut(&2).unwrap()["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    s.guilds.get_mut(&1).unwrap()["roles"][0]["permissions"] = "3072".into();
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    for part in [
        "「天空」#聊天是只读频道",
        "内容仍会进入共用聊天记录",
        "无法在这里回复或发送连通说明",
    ] {
        s.sees(part);
    }
    assert!(!s.text().contains("听不到"));
    s.click("确认连通");
    s.sees("在「天空」#聊天没发说明（bot 只能查看，不能发送消息）");
    let notices = s.owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 100);
    assert!(app.db.sync_of(200)?.is_some());
    let info = ChannelInfo {
        bot_name: "小D".into(),
        ..Default::default()
    };
    assert!(s.e.handle_message(message(10, 200, 2, "只读频道原文"), T + 1.)?);
    let Step::Request(r) = s.e.start(200, &info, T + 1.)? else {
        panic!("无模型请求")
    };
    let model = Completion {
        content: json!({"actions":[{"type":"reply","messages":["好"]}]}).to_string(),
        ..Default::default()
    };
    drop(s.e.finish(r, Ok(model), T + 2.)?);
    assert!(s.e.handle_message(message(20, 100, 1, "聊什么"), T + 3.)?);
    let Step::Request(r) = s.e.start(100, &info, T + 3.)? else {
        panic!("另一个服务器无请求")
    };
    let visible = json!(r.payload()).to_string().contains("只读频道原文");
    assert!(visible, "只读不应改变共用聊天记录的行为");
    Ok(())
}

#[test]
fn linking_rechecks_bot_overwrites_before_confirming() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let g = s.guilds.get_mut(&1).unwrap();
    g["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    g["roles"][0]["permissions"] = "3072".into();
    g["channels"][0]["permission_overwrites"] =
        json!([{"id":"999","type":1,"deny":"2048","allow":"0"}]);
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    s.sees("「花园」#聊天是只读频道");
    s.sees("暂时无法确认 bot 在「天空」#聊天的权限");
    let g = s.guilds.get_mut(&1).unwrap();
    g["channels"][0]["permission_overwrites"][0]["deny"] = "1024".into();
    s.click("确认连通");
    assert!(s.notice().contains("状态或权限刚刚变过"));
    assert!(app.db.syncs()?.is_empty() && s.owner.take_notices().is_empty());
    s.link(("花园", "#聊天"), ("天空", "#聊天"));
    s.sees("「花园」#聊天不会收到说明（bot 没有查看频道的权限）");
    assert!(!s.text().contains("只读频道"));
    Ok(())
}

/// 频道变成私密以后改的名字，别的服务器的人不该知道。
#[test]
fn a_hidden_channels_new_name_is_never_shown() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.link(("花园", "#聊天"), ("天空", "#聊天"))
        .click("确认连通");
    s.owner.take_notices();
    let g = s.guilds.get_mut(&1).unwrap();
    g["channels"][0]["nsfw"] = true.into();
    g["channels"][0]["name"] = "私密新名称".into();
    s.unlink("「天空」#聊天");
    let preview = s.text();
    assert!(!preview.contains("各发一条说明"));
    s.click("确认断开");
    let notices = s.owner.take_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 200);
    assert!(!notices[0].2.contains("私密新名称"));
    assert!(s.notice().contains("没发说明"));
    for text in [preview, s.text()] {
        assert!(
            text.contains("⚠") && text.contains("「花园」#聊天"),
            "{text}"
        );
        assert!(text.contains("频道不再公开"), "{text}");
        assert!(!text.contains("私密新名称"), "{text}");
    }
    Ok(())
}

#[test]
fn long_receipts_keep_the_operation_and_count_unlisted_warnings() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let g = s.guilds.get_mut(&1).unwrap();
    g["members"] = json!([{"user":{"id":"999"},"roles":[]}]);
    g["roles"][0]["permissions"] = "3072".into();
    let long_name = "🌠".repeat(58);
    for id in 401..=430 {
        let far = format!("{id}{long_name}");
        app.db
            .link_channels((id, 4, &far), (100, 1, "聊天"), T)
            .unwrap();
    }
    s.unlink("「花园」#聊天");
    let preview = s.text();
    s.sees("让「花园」#聊天断开连通组");
    s.click("确认断开");
    let done = s.notice();
    assert!(done.starts_with("✅ 「花园」#聊天已经断开连通组"));
    for text in [preview, done] {
        let shown = text.matches("找不到该文字频道").count();
        assert!(shown > 0);
        let rest = format!("另有 {} 条频道提示未显示", 30 - shown);
        assert!(text.contains(&rest), "{text}");
    }
    Ok(())
}

#[test]
fn spending_covers_every_server_and_warns_when_calls_are_paused() -> Test {
    let app = App::new()?;
    let day = Budget::new(&app.db, &app.cfg)?.day(T)?;
    app.db.record_usage(&UsageRecord {
        ts: T,
        day: &day,
        guild_id: 2,
        channel_id: 200,
        kind: "mention",
        cost: 0.125,
        outcome: "uncertain",
        ..Default::default()
    })?;
    let mut s = app.session()?;
    s.open();
    s.sees(&format!("今天（{day}）一共花了 **$0.1250**，全局上限 $3"));
    s.sees("**天空**：$0.1250 / $1 · 调用 1 次（含 1 笔待核对估算）");
    let text = s.text();
    let at = |name: &str| text.find(name).unwrap();
    assert!(at("**天空**") < at("**花园**"), "花得多的排前面");
    assert!(!text.contains("⚠️"));
    // 选了一个服务器，只写它的。
    s.choose("改哪里：天空");
    assert!(!s.text().contains("**花园**"));
    s.sees("一共花了 **$0.1250**");

    assert!(s.e.handle_message(message(77, 100, 1, "你好"), T - 2.)?);
    let Step::Request(r) = s.e.start(100, &ChannelInfo::default(), T - 2.)? else {
        panic!()
    };
    let refused = Failure::Rejected {
        status: Some(402),
        usage: None,
    };
    drop(s.e.finish(r, Err(refused), T - 1.)?);
    s.open().sees("⚠️ DeepSeek 调用暂停中（余额不足");
    assert!(
        !support::buttons(&s.screen.shown)
            .iter()
            .any(|b| b.1 == "各服务器")
    );

    // 服务器多了：首页写前几个，其余的一页一页看，从那里也能选一个去改。
    for id in 4..=70 {
        let name = format!("第{id}个服务器{}", "🌠".repeat(45));
        s.guilds.insert(id, json!({"id":id,"name":name}));
    }
    s.open().sees("还有 62 个服务器，点「各服务器」看");
    assert_eq!(s.text().matches("调用 ").count(), 8);
    s.click("各服务器");
    let mut shown = Vec::new();
    loop {
        s.sees("一共花了 **$0.1250**");
        let options = support::options(&s.screen.shown);
        let ids = options
            .iter()
            .map(|(_, o)| o["value"].as_str().unwrap().parse().unwrap());
        shown.extend(ids.collect::<Vec<u64>>());
        if support::button(&s.screen.shown, "下一页")["disabled"] == true {
            break;
        }
        s.click("下一页");
    }
    shown.sort_unstable();
    assert_eq!(shown, s.guilds.keys().copied().collect::<Vec<_>>());
    s.click("上一页").choose("第51个");
    s.sees("### 主人面板 · 第51个");
    let chosen = support::options(&s.screen.shown);
    let chosen: Vec<_> = chosen
        .iter()
        .filter(|(_, o)| o["default"] == true)
        .collect();
    assert!(
        chosen[0].1["label"]
            .as_str()
            .unwrap()
            .starts_with("改哪里：第51个")
    );
    s.now = T + 3601.;
    s.open();
    assert!(!s.text().contains("暂停中"));
    Ok(())
}

/// 点确认时频道里正说着话：先不改，按钮留着，说完再点一次就成。
#[test]
fn a_busy_channel_keeps_the_confirm_button() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    for (mid, linked) in [(10, false), (11, true)] {
        let label = if linked {
            s.unlink("「花园」#聊天");
            "确认断开"
        } else {
            s.link(("花园", "#聊天"), ("天空", "#聊天"));
            "确认连通"
        };
        assert!(s.e.handle_message(message(mid, 100, 1, "在吗"), T + 1.)?);
        let talking = s.e.start(100, &ChannelInfo::default(), T + 1.)?;
        assert!(matches!(talking, Step::Request(_)));
        s.click(label);
        s.sees("⚠️ 频道里有一轮对话还没说完，这次没改");
        assert_eq!(app.db.sync_of(100)?.is_some(), linked);
        drop(talking);
        s.e.handle_delete(100, &[mid])?;
        let sure = s.id_of(label);
        s.press(&sure);
        assert!(s.notice().starts_with('✅'), "{}", s.notice());
        assert_eq!(app.db.sync_of(100)?.is_some(), !linked);
        s.press(&sure);
        assert!(s.notice().contains("已经点过一次了"));
    }
    Ok(())
}
