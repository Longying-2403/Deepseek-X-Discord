//! /ds 面板和交互的解析。用 Discord 的事件形状直接驱动分派器，照着面板上的字去点。
use dsbot::{
    config::{AppConfig, REACH_LEVELS},
    discord::commands::{Context, Effect, control, global, manages, parse, personal, reply},
    engine::{Engine, Outgoing, Step, reminders::button_id},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store, reminders::Reminder},
};
use serde_json::{Value, json};

#[path = "panel/session.rs"]
mod session;
#[path = "panel/support.rs"]
mod support;
use session::{Panel, Screen};

type Test = rusqlite::Result<()>;
const NOW: f64 = 1_790_000_000.;

fn event(kind: u64, data: Value) -> Value {
    json!({"id":"10001","type":kind,"guild_id":"1","channel_id":"10",
        "member":{"nick":"甲","user":{"id":"11","username":"AAA"},"permissions":"32"},"data":data})
}
fn private(mut event: Value) -> Value {
    event["guild_id"] = Value::Null;
    event["channel_id"] = "900".into();
    event["user"] = event["member"]["user"].take();
    event["member"] = Value::Null;
    event
}

struct App {
    db: Store,
    cards: CardStore,
    memory: MemoryStore,
    cfg: AppConfig,
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cards: CardStore::in_memory()?,
            memory: MemoryStore::in_memory()?,
            cfg: AppConfig::default(),
        })
    }
    fn engine(&self) -> rusqlite::Result<Engine<'_>> {
        Engine::new(&self.db, &self.cfg, Some(99))?.with_memory(&self.cards, &self.memory, NOW)
    }
    fn session(&self) -> rusqlite::Result<Session<'_>> {
        Ok(Session {
            app: self,
            e: self.engine()?,
            guilds: Some(vec![(1, "甲服".into()), (2, "乙服".into())]),
            user: 11,
            direct: false,
            now: NOW,
            effect: Effect::None,
            screen: Screen::default(),
        })
    }
    fn remind(&self, owner: i64, status: &str, after: f64, text: &str) -> rusqlite::Result<i64> {
        self.db.add_reminder(&Reminder {
            id: 0,
            owner_id: owner,
            owner_name: "甲".into(),
            guild_id: 1,
            channel_id: 10,
            dm: false,
            private: false,
            targets: vec![(owner, "甲".into())],
            text: text.into(),
            say: None,
            due_at: NOW + after,
            created_at: NOW,
            status: status.into(),
        })
    }
}

/// 一个人开着的 /ds。direct 是在私信里开的。
struct Session<'a> {
    app: &'a App,
    e: Engine<'a>,
    /// 查到他在哪些服务器里。None 是一时查不到。
    guilds: Option<Vec<(u64, String)>>,
    user: u64,
    direct: bool,
    now: f64,
    effect: Effect,
    screen: Screen,
}
impl Session<'_> {
    fn open(&mut self) -> &mut Self {
        self.act(2, json!({"name":"ds"}));
        assert_eq!(self.screen.shown["type"], 4);
        self
    }
    /// 按了一个不是面板给的编号，返回它说的话。
    fn forge(&mut self, id: &str) -> String {
        let out = self.send(3, support::press(id));
        out["data"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
    fn card(&self) -> Option<String> {
        let card = self.app.cards.get(1, self.user as i64).unwrap();
        card.map(|c| c.text)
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
        let mut event = event(kind, data);
        event["member"]["user"]["id"] = self.user.to_string().into();
        if self.direct {
            event = private(event);
        }
        let i = parse(&event, Some(99), Some(2)).expect("有效交互");
        let ctx = Context {
            db: &self.app.db,
            cfg: &self.app.cfg,
            owner: Some(99),
            guilds: self.guilds.as_deref(),
            now: self.now,
        };
        let (out, effect) = personal(&i, &mut self.e, &ctx).unwrap().expect("个人命令");
        self.effect = effect;
        if out["data"]["content"].is_string() {
            assert_eq!(out["data"]["flags"], 64);
            assert_eq!(out["data"]["allowed_mentions"]["parse"], json!([]));
        } else {
            support::check(&out);
        }
        out
    }
}

/// 每种身份一个入口：群友两个，管理员多一个，主人再多一个。
#[test]
fn there_is_one_command_per_role_and_only_songs_take_an_argument() {
    let (all, owner) = (global(), control());
    let names = |list: &Value| {
        let list = list.as_array().unwrap().iter();
        list.map(|c| c["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&all), ["dsadmin", "ds", "ds-music"]);
    assert_eq!(names(&owner), ["dsowner"]);
    for command in all
        .as_array()
        .unwrap()
        .iter()
        .chain(owner.as_array().unwrap())
    {
        let about = command["description"].as_str().unwrap().chars().count();
        assert!((1..=100).contains(&about));
        let options = names(&command["options"]);
        let song = command["name"] == "ds-music";
        assert_eq!(options, if song { vec!["歌"] } else { vec![] });
        // 不带参数能用，多带了不认识的、旧版的子命令，都不收。
        let ask = |options: Value| {
            let e = event(2, json!({"name":command["name"],"options":options}));
            parse(&e, Some(11), Some(1)).map(|i| i.options)
        };
        assert_eq!(ask(json!([])).ok(), Some(json!({})));
        for old in [
            json!([{"name":"user","type":3,"value":"9"}]),
            json!([{"name":"状态","type":1}]),
            json!([{"name":"提醒","type":2,"options":[{"name":"查看","type":1}]}]),
        ] {
            assert!(ask(old).is_err(), "{}", command["name"]);
        }
        let given = |v: Value| ask(json!([{"name":"歌","type":3,"value":v}])).ok();
        assert_eq!(given(json!("晴天")), song.then(|| json!({"歌":"晴天"})));
        for bad in [json!(""), json!("长".repeat(201)), json!(7)] {
            assert_eq!(given(bad), None);
        }
        let twice = json!({"name":"歌","type":3,"value":"晴天"});
        assert!(ask(json!([twice, twice])).is_err());
        // 右键菜单里的同名命令不是我们注册的。
        let menu = event(2, json!({"name":command["name"],"type":2}));
        assert!(parse(&menu, Some(11), Some(1)).is_err());
    }
}

#[test]
fn actor_and_control_server_are_both_required() {
    let owner = event(2, json!({"name":"dsowner"}));
    assert!(parse(&owner, Some(11), Some(2)).is_err());
    assert!(parse(&owner, Some(99), Some(1)).is_err());
    assert!(parse(&owner, Some(11), Some(1)).is_ok());
    assert!(parse(&private(owner), Some(11), None).is_err());
    let mut admin = event(2, json!({"name":"dsadmin"}));
    for (bits, ok) in [
        ("0", false),
        ("16", false),
        ("32", true),
        ("8", true),
        ("abc", false),
    ] {
        admin["member"]["permissions"] = bits.into();
        assert_eq!(manages(&admin), ok);
        assert_eq!(parse(&admin, Some(11), Some(1)).is_ok(), ok);
    }
    assert!(parse(&private(admin), Some(11), Some(1)).is_err());
    let music = event(2, json!({"name":"ds-music"}));
    assert!(parse(&music, None, None).is_ok());
    assert!(parse(&private(music), None, None).is_err());
}

#[test]
fn component_permissions_and_context_are_rechecked_after_the_command() {
    for key in ["p8owner:all:yes:7", "news:send:42"] {
        let press = event(3, json!({"custom_id":key}));
        assert!(parse(&press, Some(11), Some(1)).is_ok());
        assert!(parse(&press, Some(90), Some(1)).is_err());
        assert!(parse(&press, Some(11), Some(2)).is_err());
        assert!(parse(&private(press), Some(11), None).is_err());
    }
    // 面板上的按钮、选单、弹窗，每一次都看按的人有没有管理权限。
    let form = json!({"custom_id":"p8admin:c:mem-new","components":[]});
    for (kind, data) in [
        (3, json!({"custom_id":"p8admin:c:home"})),
        (3, json!({"custom_id":"p8admin:c:go","values":["g"]})),
        (5, form),
    ] {
        let mut press = event(kind, data);
        assert!(parse(&press, None, None).is_ok());
        press["member"]["permissions"] = "0".into();
        assert!(parse(&press, Some(11), Some(1)).is_err());
        press["member"]["permissions"] = "32".into();
        assert!(parse(&private(press), Some(11), Some(1)).is_err());
    }
    let mut actor = event(2, json!({"name":"ds"}));
    actor["channel"] = json!({"id":"10","guild_id":"2","type":0});
    assert!(parse(&actor, None, None).is_err());
    actor["channel"] = json!({"id":"12","guild_id":"1","type":0});
    assert!(parse(&actor, None, None).is_err());
    let mut group = private(actor);
    group["channel"] = json!({"id":"900","type":3});
    assert!(parse(&group, None, None).is_err());
}

/// 选单只收单选，弹窗里能带一个文件。多出来的、写坏的都当成无效交互。
#[test]
fn menus_and_uploads_carry_exactly_one_value() {
    let pick = |values: Value| event(3, json!({"custom_id":"p8admin:c:go","values":values}));
    let i = parse(&pick(json!(["g"])), None, None).unwrap();
    assert_eq!(i.options["value"], "g");
    for bad in [
        json!(["a", "b"]),
        json!([7]),
        json!("g"),
        json!(["长".repeat(101)]),
    ] {
        assert!(parse(&pick(bad.clone()), None, None).is_err(), "{bad}");
    }
    for kind in [3, 19] {
        let send = |values: Value| {
            event(
                5,
                json!({"custom_id":"p8admin:c:img-new","components":[
                    {"type":18,"component":{"type":kind,"custom_id":"image","values":values}},
                    {"type":18,"component":{"type":4,"custom_id":"name","value":"叹气"}}]}),
            )
        };
        let i = parse(&send(json!(["17"])), None, None).unwrap();
        assert_eq!(i.options, json!({"image":"17","name":"叹气"}));
        for bad in [
            json!([]),
            json!(["17", "18"]),
            json!([17]),
            json!(["7".repeat(101)]),
        ] {
            assert!(parse(&send(bad.clone()), None, None).is_err(), "{bad}");
        }
    }
}

/// 从首页开始，每个按钮、每个选项都点一遍，弹窗也都交一次。服务器里、私信里各来一遍。
#[test]
fn every_button_and_option_answers_within_discords_limits() -> Test {
    for direct in [false, true] {
        let app = App::new()?;
        app.db.switch_dm(900, 11, 1)?;
        app.db.set_dm_prompt(11, 1, "说话短一点")?;
        for (scope, text) in [(1, "初稿"), (1, &*"长_文*".repeat(500))] {
            app.cards.put(scope, 11, "甲", text, "command", NOW)?;
        }
        for n in 0..45 {
            let text = format!("第{n}件 *事* {}", "长".repeat(n * 4));
            app.memory.dm_add(11, &text, n % 3 == 0, "user", NOW)?;
        }
        for n in 0..30 {
            let status = ["set", "missed", "uncertain"][n % 3];
            app.remind(11, status, 60. * n as f64 + 60., &"出门带伞".repeat(n + 1))?;
        }
        let mut s = app.session()?;
        s.e.share_dm_memory(11, 2, Some("甲"))?;
        s.direct = direct;
        s.guilds = Some(
            (1..=40)
                .map(|n| (n, "很长的服务器名字".repeat(12)))
                .collect(),
        );
        s.open();
        let pressed = s.crawl(|_| false);
        let verbs: Vec<_> = pressed
            .iter()
            .map(|id| id.split(':').nth(1).unwrap())
            .collect();
        for verb in [
            "home",
            "card",
            "card-edit",
            "card-undo",
            "card-del",
            "card-sure",
            "dm",
            "dm-search",
            "dm-set",
            "dm-sure",
            "prompt",
            "reach",
            "reach-set",
            "reach-ask",
            "news",
            "mem",
            "mem-pick",
            "mem-del",
            "mem-hide",
            "mem-show",
            "mem-share",
            "mem-keep",
            "mem-clear",
            "mem-sure",
            "rem",
            "rem-pick",
            "rem-del",
            "wipe",
            "wipe-sure",
        ] {
            assert!(verbs.contains(&verb), "没有点到 {verb}");
        }
    }
    Ok(())
}

/// 编号里不写是谁的，写了也不认。看不懂的、上一版的按钮都当过期，什么都不改。
#[test]
fn forged_and_outdated_buttons_change_nothing() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.memory.dm_add(11, "喜欢猫", false, "user", NOW)?;
    app.memory.dm_add(12, "喜欢狗", false, "user", NOW)?;
    let mine = app.remind(11, "set", 600., "回信")?;
    let mut s = app.session()?;
    s.open().click("私信记忆 1").choose("(1)");
    let delete = support::button(&s.screen.shown, "删掉这条")["custom_id"].clone();
    // 别人按了同样的编号，动的是他自己那边的；内容对不上就不动。
    let mut other = app.session()?;
    other.user = 12;
    other.act(3, support::press(delete.as_str().unwrap()));
    assert!(other.notice().contains("已经不在了，或者刚刚变过"));
    assert_eq!(app.memory.dm_entries(12)?.len(), 1);
    other.act(3, support::press(&format!("p8me:rem-del:{mine}:0")));
    assert!(other.notice().contains("已经到点或者取消了"));
    assert_eq!(app.db.reminder(mine)?.unwrap().status, "set");

    for id in [
        "p8me:",
        "p8me:胡说",
        "p8me:news",
        "p8me:news:也许",
        "p8me:reach-set:max",
        "p8me:dm-sure:abc",
        "p8me:dm-set",
        "p8me:card-save:1:1:9",
        "p8me:prompt-save:1:9",
        "p8me:reach-hours",
        "p8me:dm-find",
    ] {
        assert!(s.forge(id).contains("过期"), "{id}");
    }
    let stray = s.send(5, json!({"custom_id":"p8me:wipe-sure:9","components":[]}));
    assert!(stray["data"]["content"].as_str().unwrap().contains("过期"));
    // 不是这个面板的按钮，交给外层说已经失效。
    let i = parse(&event(3, json!({"custom_id":"p8:dm:old:7"})), None, None).unwrap();
    let ctx = Context {
        db: &app.db,
        cfg: &app.cfg,
        owner: None,
        guilds: None,
        now: NOW,
    };
    assert!(personal(&i, &mut app.engine()?, &ctx)?.is_none());
    assert_eq!(app.memory.dm_entries(11)?.len(), 1);
    assert!(app.db.dm_reach(11)?.is_none() && !app.db.announce_off(11)?);
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

/// 换服务器会清空私信记录，所以先问一声。没有记录可清的直接换。
#[test]
fn changing_the_dm_server_asks_first_when_a_chat_would_be_lost() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.direct = true;
    s.open();
    s.sees("**私信用的服务器**：还没选");
    s.click("私信用的服务器/选一个").choose("甲服");
    assert_eq!(s.notice(), "✅ 私信现在用「甲服」的人设和长期记忆");
    assert_eq!(s.effect, Effect::Moved);
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));

    s.click("私信用的服务器/换一个").choose("乙服");
    s.sees("把私信换到「乙服」？");
    s.sees("之前的私信聊天记录会清空");
    assert_eq!(
        (s.effect, app.db.dm_home(11)?),
        (Effect::None, Some((1, Some(900))))
    );
    s.click("‹ 不换，返回").choose("乙服").click("确认换过去");
    assert!(s.notice().ends_with("，之前的私信聊天记录清空了"));
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    // 选了现在这个，等于没换。选单里标着现在用的是哪个。
    s.click("私信用的服务器/换一个");
    let marked = support::options(&s.screen.shown);
    let marked: Vec<_> = marked.iter().map(|(_, o)| o["default"] == true).collect();
    assert_eq!(marked, [false, true]);
    s.choose("乙服");
    assert_eq!(s.notice(), "✅ 私信现在用「乙服」的人设和长期记忆");

    // 点的时候已经不在那里、那边关掉了私信、一时查不到，都不换。
    s.click("私信用的服务器/换一个");
    let move_to_first = support::option(&s.screen.shown, "甲服");
    let data = support::pick(move_to_first.0, move_to_first.1);
    s.guilds = Some(vec![(2, "乙服".into())]);
    let refused = |s: &mut Session<'_>| {
        let out = s.send(3, data.clone());
        out["data"]["content"].as_str().unwrap().to_owned()
    };
    assert!(refused(&mut s).contains("没有换"));
    s.guilds = None;
    assert!(refused(&mut s).contains("暂时查不到"));
    s.guilds = Some(vec![(1, "甲服".into())]);
    s.e.settings
        .set(Scope::Guild(1), "dm", &json!("关"))
        .unwrap();
    assert!(refused(&mut s).contains("没有换"));
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    // 在关掉私信的服务器里打开，说清楚为什么它不在单子上。
    s.direct = false;
    s.guilds = Some(vec![]);
    s.open().click("私信用的服务器/选一个");
    s.sees("没有找到能选的服务器");
    s.sees("这个服务器关掉了私信，所以选不了");
    Ok(())
}

/// 服务器多得列不下，或者找不到想要的，就写名字找。
#[test]
fn a_long_server_list_can_be_searched_by_name() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.guilds = Some((1..=30).map(|n| (n, format!("第{n}服"))).collect());
    s.open().click("私信用的服务器/选一个");
    assert_eq!(support::options(&s.screen.shown).len(), 25);
    // 按名字找由外层照着写的字去查，这里直接给出查到的。
    s.click("按名字找");
    s.guilds = Some(vec![(30, "第30服".into())]);
    // 找到的不是想要的，还能再写一次。
    s.submit("30");
    support::button(&s.screen.shown, "按名字找");
    s.choose("第30服");
    assert_eq!(app.db.dm_home(11)?, Some((30, None)));
    s.guilds = Some(vec![(30, "第30服".into())]);
    s.open().click("私信用的服务器/换一个");
    assert!(
        !support::buttons(&s.screen.shown)
            .iter()
            .any(|b| b.1 == "按名字找")
    );
    Ok(())
}

#[test]
fn personal_prompts_are_kept_per_server_and_stale_forms_are_refused() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open();
    assert!(!s.text().contains("个人提示词"), "还没选服务器，不用写");
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "旧偏好")?;
    s.open();
    assert!(
        !s.text().contains("旧偏好"),
        "首页不写原文，免得旁边的人看到"
    );
    s.click("个人提示词/修改");
    let input = &s.screen.form["data"]["components"][0]["component"];
    assert_eq!(input["value"], "旧偏好");
    let form = s.screen.form.clone();
    // 别人拿着这张框交：写的是他自己的，这里他没选过服务器，什么都不存。
    s.user = 12;
    s.submit("错误写入");
    s.user = 11;
    let empty = json!({"custom_id":form["data"]["custom_id"],"components":[]});
    s.act(5, empty);
    assert!(s.notice().contains("没有收到内容"));
    s.submit(&"长".repeat(1001));
    assert!(s.notice().contains("最多 1000 字"));
    assert_eq!(app.db.dm_prompt(11, 1)?, "旧偏好");
    s.submit("  新偏好 ");
    assert_eq!(app.db.dm_prompt(11, 1)?, "新偏好");
    // 框开着的时候换了服务器、开得太久，都不存。
    s.click("私信用的服务器/换一个")
        .choose("乙服")
        .click("确认换过去");
    s.screen.form = form.clone();
    s.submit("不应保存");
    assert!(s.notice().contains("刚刚换了"));
    s.click("私信用的服务器/换一个")
        .choose("甲服")
        .click("确认换过去");
    s.now += 901.;
    s.screen.form = form;
    s.submit("也不应保存");
    assert!(s.notice().contains("开得太久"));
    assert_eq!(app.db.dm_prompt(11, 1)?, "新偏好");
    assert!(app.db.dm_prompt(11, 2)?.is_empty() && app.db.dm_prompt(12, 1)?.is_empty());
    // 一时查不到在不在那里，不改。
    s.guilds = None;
    let out = s.send(3, support::press("p8me:prompt"));
    assert!(
        out["data"]["content"]
            .as_str()
            .unwrap()
            .contains("暂时查不到")
    );
    Ok(())
}

#[test]
fn a_card_is_written_undone_and_deleted_only_by_its_owner() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    let mut s = app.session()?;
    s.open().click("人设卡/写一张");
    let form = s.screen.form.clone();
    // 别人交同一张框，写的是他自己的。
    s.user = 17;
    s.submit("我是十七");
    assert_eq!(s.card().as_deref(), Some("我是十七"));
    s.user = 11;
    assert_eq!(s.card(), None);
    s.submit("初稿");
    assert_eq!(s.notice(), "✅ 人设卡存好了");
    let buttons = |s: &Session<'_>| {
        let all = support::buttons(&s.screen.shown);
        all.iter().map(|b| b.1.to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(buttons(&s), ["‹ 返回", "修改", "删掉"], "还没有上一版");
    s.click("修改").submit("第二版 *加粗*");
    s.sees("> 第二版 \\*加粗\\*");
    s.click("修改").submit("第二版 *加粗*");
    assert_eq!(s.notice(), "人设卡没有改动");
    s.click("修改").submit(&"长".repeat(4001));
    assert!(s.notice().contains("⚠️ 没存：人设卡最多"));
    // 在私信里打开，是私信用的那个服务器里的那张。
    s.direct = true;
    s.open();
    s.sees("私信用的那个服务器里的那张");
    s.click("人设卡/查看").click("改回上一版");
    assert_eq!(s.card().as_deref(), Some("初稿"));
    s.click("删掉");
    s.sees("以前的旧版本也会一起删掉");
    let sure = support::button(&s.screen.shown, "确认删掉")["custom_id"].clone();
    s.click("‹ 不删，返回").click("修改").submit("第三版");
    // 问过以后又改了：不删。
    s.act(3, support::press(sure.as_str().unwrap()));
    assert!(s.notice().contains("刚刚变过"));
    s.click("删掉").click("确认删掉");
    assert_eq!(s.notice(), "✅ 人设卡和旧版本都删掉了");
    assert!(s.card().is_none() && app.cards.own_texts(1, 11)?.is_empty());
    assert!(app.cards.get(1, 17)?.is_some());
    assert_eq!(buttons(&s), ["‹ 返回", "写一张"]);
    // 清空编辑框也是删掉，但是留着上一版：首页的按钮要能走到「改回上一版」。
    s.click("写一张").submit("第四版").click("修改").submit(" ");
    assert!(s.notice().contains("还能改回上一版"));
    assert_eq!(buttons(&s), ["‹ 返回", "写一张", "改回上一版"]);
    s.click("‹ 返回").click("人设卡/查看").click("改回上一版");
    assert_eq!(s.card().as_deref(), Some("第四版"));
    s.click("删掉").click("确认删掉");

    // 框开着的时候加入了服务器组、开得太久，都不存。
    s.direct = false;
    s.open().click("人设卡/写一张");
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    s.submit("旧服的人设");
    assert!(s.notice().contains("共用范围刚刚变了"));
    s.now += 901.;
    s.screen.form = form;
    s.submit("太晚了");
    assert!(s.notice().contains("开得太久"));
    assert!(app.cards.get(-1, 11)?.is_none() && s.card().is_none());
    Ok(())
}

/// 存了卡这里却用不上，说清楚为什么。
#[test]
fn a_saved_card_says_when_it_will_not_be_used_here() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.e.settings
        .set(Scope::Channel(10), "cards", &json!(false))
        .unwrap();
    s.open().click("人设卡/写一张").submit("叫我阿甲");
    assert_eq!(
        s.notice(),
        "✅ 人设卡存好了\n⚠️ 这里关掉了人设卡，暂时不会用上。"
    );
    // 在私信里还没选过服务器，不知道写到哪里。
    s.direct = true;
    s.open();
    s.sees("先选好私信用哪个服务器，再来写");
    assert!(s.forge("p8me:card-edit").contains("先选好私信用哪个服务器"));
    // 私信用的那个用不了了，也不写。
    app.db.switch_dm(900, 11, 1)?;
    s.guilds = Some(vec![(2, "乙服".into())]);
    assert!(s.forge("p8me:card-edit").contains("用不了了"));
    s.guilds = None;
    assert!(s.forge("p8me:card-edit").contains("暂时查不到"));
    Ok(())
}

/// 几个服务器共用一张卡时：名字以第一个服务器的为准，在私信里改也不换名字，合并留下的另一张能换回来。
#[test]
fn a_shared_card_keeps_its_name_and_can_be_swapped_after_a_merge() -> Test {
    let app = App::new()?;
    app.cards.put(1, 11, "甲", "组里的", "chat", NOW)?;
    app.cards.put(2, 11, "阿乙", "别服的", "chat", NOW)?;
    for gid in [2, 1] {
        app.db.join_group(gid, -1, NOW)?;
    }
    app.cards.merge_scope(2, -1, NOW)?;
    app.cards.merge_scope(1, -1, NOW)?;
    app.db.switch_dm(900, 11, 1)?;
    let card = || app.cards.get(-1, 11).unwrap().unwrap();
    assert_eq!((&*card().name, &*card().text), ("阿乙", "别服的"));
    let mut s = app.session()?;
    s.direct = true;
    s.open().click("人设卡/查看").click("换成合并前的另一张");
    assert_eq!(
        s.notice(),
        "✅ 换成合并时留下的另一张了，原来那张存成了旧版本"
    );
    assert_eq!((&*card().name, &*card().text), ("阿乙", "组里的"));
    s.click("改回上一版");
    assert_eq!(s.notice(), "✅ 已改回上一版");
    s.click("修改").submit("在私信里改的");
    assert_eq!(
        (&*card().name, &*card().text),
        ("阿乙", "在私信里改的"),
        "私信里没有服务器昵称"
    );
    // 在后来才进组的服务器里改，也不换；记下他在那里出现过。
    s.direct = false;
    s.open()
        .click("人设卡/查看")
        .click("修改")
        .submit("在一服改的");
    assert_eq!((&*card().name, &*card().text), ("阿乙", "在一服改的"));
    assert!(app.cards.seen_in(-1)?[&11].contains(&1));
    Ok(())
}

/// 人设卡各服务器一张的时候，和别的服务器连通的频道里不附人设卡，存的时候要说。
#[test]
fn a_card_saved_in_a_linked_channel_says_it_is_not_used_there() -> Test {
    let app = App::new()?;
    app.db
        .link_channels((10, 1, "茶室"), (20, 2, "闲聊"), NOW)
        .unwrap();
    let mut s = app.session()?;
    s.open().click("人设卡/写一张").submit("叫我阿甲");
    s.sees("⚠️ 这个频道和别的服务器的频道连通了，人设卡在这里不会用");
    Ok(())
}

/// 数据搬给另一个 bot 以后私信频道号会变。那个号已经是别人的，就什么都不动。
#[test]
fn a_private_channel_that_belongs_to_someone_else_is_never_taken_over() -> Test {
    let app = App::new()?;
    app.db.switch_dm(901, 11, 1)?;
    app.db.switch_dm(900, 12, 1)?;
    let mut s = app.session()?;
    s.direct = true;
    s.open().click("私信用的服务器/换一个");
    let (id, value) = support::option(&s.screen.shown, "甲服");
    let out = s.send(3, support::pick(id, value));
    let why = out["data"]["content"].as_str().unwrap();
    assert!(why.contains("私信频道变了"), "{why}");
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(901))));
    assert_eq!(app.db.dm_home(12)?, Some((1, Some(900))));
    // 不是别人的，就跟着换过去，服务器照旧。
    app.db.set_dm_home(12, 1, Some(902))?;
    s.choose("甲服");
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    Ok(())
}

#[test]
fn memories_are_paged_marked_and_deleted_one_by_one() -> Test {
    let app = App::new()?;
    app.memory.dm_add(22, "其他人的私信", false, "user", NOW)?;
    for n in 0..30 {
        let text = format!("第 {n} 条。{}", "私".repeat(80));
        app.memory.dm_add(11, &text, true, "user", NOW)?;
    }
    let mut s = app.session()?;
    s.open().click("私信记忆 30");
    s.sees("30 / ");
    s.sees("第 1 / 2 页");
    assert!(!s.text().contains("其他人的私信"));
    s.click("下一页");
    s.sees("(30) 第 29 条。");
    s.sees(&format!("{}〔敏感〕", "私".repeat(80)));
    s.click("上一页").choose("(1)");
    let shared = || app.memory.dm_get(11, 1).unwrap().unwrap().shared_as;
    // 敏感的没有「设为可共享」，编一个编号来按也不行。
    let id = support::button(&s.screen.shown, "设为不敏感")["custom_id"].clone();
    let share = id.as_str().unwrap().replace("mem-show", "mem-share");
    s.act(3, support::press(&share));
    assert!(s.notice().contains("敏感的不能共享"));
    assert!(shared().is_none());
    s.click("设为不敏感").click("设为可共享");
    assert_eq!(shared().as_deref(), Some("甲"));
    s.click("取消共享");
    assert!(shared().is_none());
    s.click("设为可共享").click("设为敏感");
    assert!(shared().is_none(), "改成敏感就不再共享");
    let old = support::button(&s.screen.shown, "删掉这条")["custom_id"].clone();
    s.click("删掉这条");
    assert!(s.notice().starts_with("✅ 已删掉第 1 条：第 0 条。"));
    s.act(3, support::press(old.as_str().unwrap()));
    assert!(s.notice().contains("已经不在了"));
    assert_eq!(app.memory.dm_entries(11)?.len(), 29);
    assert!(app.memory.dm_get(22, 1)?.is_some());

    // 全部清空前再问一次，问过以后又记了新的就不清。
    s.click("全部清空");
    s.sees("29 条私信记忆会全部删掉");
    app.memory.dm_add(11, "刚记的", false, "user", NOW)?;
    s.click("确认清空");
    assert!(s.notice().contains("没有清空"));
    // 条数一样，内容换了一条，也不清。
    s.click("全部清空");
    app.memory.dm_delete(11, 5)?;
    app.memory.dm_add(11, "换上来的", false, "user", NOW)?;
    s.click("确认清空");
    assert!(s.notice().contains("没有清空"));
    s.click("全部清空").click("确认清空");
    assert!(s.notice().starts_with("✅ 已清空 30 条私信记忆"));
    assert!(app.memory.dm_entries(11)?.is_empty());
    s.act(3, support::press("p8me:mem-clear"));
    assert_eq!(s.notice(), "目前没有私信记忆");
    assert_eq!(app.memory.dm_entries(22)?.len(), 1);
    // 私信用的服务器关掉了私信记忆，说一声不再记新的。
    app.db.switch_dm(900, 11, 1)?;
    s.e.settings
        .set(Scope::Guild(1), "dm_memory", &json!(false))
        .unwrap();
    s.open().click("私信记忆");
    s.sees("关掉了私信记忆：现在不记新的");
    Ok(())
}

/// 频道里那张提醒卡大家都看得到，只有本人在原来的频道点才算数。
#[test]
fn a_reminder_card_is_confirmed_only_by_its_owner_in_its_channel() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    let rid = app.remind(11, "pending", 600., "回信")?;
    let mut press = |event: Value| {
        let i = parse(&event, Some(99), Some(2)).unwrap();
        let ctx = Context {
            db: &app.db,
            cfg: &app.cfg,
            owner: Some(99),
            guilds: None,
            now: NOW,
        };
        personal(&i, &mut e, &ctx).unwrap().unwrap().0
    };
    let confirm = event(3, json!({"custom_id":button_id(true,rid)}));
    let mut wrong = confirm.clone();
    wrong["channel_id"] = "21".into();
    assert_eq!(press(wrong)["type"], 4);
    let mut other = confirm.clone();
    other["member"]["user"]["id"] = "12".into();
    assert_eq!(press(other)["type"], 4);
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "pending");
    let result = press(confirm);
    assert_eq!(result["type"], 7);
    assert_eq!(result["data"]["components"], json!([]));
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
    Ok(())
}

/// 列出来以后又多了一条更早的，点的仍然是原来那一条。
#[test]
fn reminders_are_cancelled_by_number_even_when_the_order_changed() -> Test {
    let app = App::new()?;
    let later = app.remind(11, "set", 600., "晚一点")?;
    let early = app.remind(11, "set", 300., "早一点")?;
    app.remind(12, "set", 100., "别人的")?;
    let mut s = app.session()?;
    s.direct = true;
    s.open().click("提醒 2");
    let list = s.text();
    let top = list.lines().find(|l| l.starts_with('(')).unwrap();
    assert!(
        top.starts_with(&format!("({early}) ")) && top.contains("早一点"),
        "{top}"
    );
    assert!(top.ends_with(" · <#10> · 提醒你：早一点"), "{top}");
    assert!(!list.contains("别人的"));
    let newest = app.remind(11, "set", 120., "临时插入")?;
    s.choose(&format!("({early})")).click("取消提醒");
    assert_eq!(s.notice(), format!("✅ 已取消：{top}"));
    let status = |id| app.db.reminder(id).unwrap().unwrap().status;
    assert_eq!(
        [early, newest, later].map(status),
        ["cancelled", "set", "set"]
    );
    s.sees("临时插入");
    // 错过的列着，看过可以拿掉；不确定的只能看。
    let missed = app.remind(11, "missed", -60., "错过了")?;
    app.remind(11, "uncertain", -90., "不知道")?;
    s.click("‹ 返回").click("提醒 4");
    s.sees("### 我的提醒 · 2 / ");
    s.choose(&format!("({missed})"));
    s.sees("〔错过了：到点时它不在线〕");
    s.click("不用再列出来");
    assert_eq!(status(missed), "cancelled");
    s.click("‹ 返回").click("提醒 3");
    s.sees("〔不确定发出去没有，去那边看一眼〕");
    Ok(())
}

#[test]
fn preferences_leave_the_same_users_other_guild_reply_in_flight() -> Test {
    for preference in ["个人提示词", "低", "关", "时段"] {
        let app = App::new()?;
        app.db.switch_dm(900, 11, 1)?;
        let mut s = app.session()?;
        if matches!(preference, "关" | "时段") {
            s.open().click("主动私信/调整").click("低");
            assert!(app.db.dm_reach(11)?.is_some());
        }
        // 同一用户在甲服归属的私信和乙服公开频道同时等待回复。
        let message = |private| IncomingMessage {
            message_id: if private { 901 } else { 201 },
            channel_id: if private { 900 } else { 200 },
            guild_id: if private { 1 } else { 2 },
            private,
            author_id: 11,
            author_name: "甲".into(),
            text: "你好".into(),
            mentions_bot: !private,
            ..Default::default()
        };
        assert!(s.e.handle_message(message(true), NOW - 5.)?);
        assert!(s.e.handle_message(message(false), NOW - 5.)?);
        let info = ChannelInfo {
            bot_name: "小D".into(),
            dm_user: Some(11),
            dm_with: Some("甲".into()),
            ..Default::default()
        };
        let Step::Request(direct) = s.e.start(900, &info, NOW)? else {
            panic!("预期私信请求")
        };
        let Step::Request(public) = s.e.start(200, &ChannelInfo::default(), NOW)? else {
            panic!("预期乙服请求")
        };
        s.open();
        if preference == "个人提示词" {
            s.click("个人提示词/写一份").submit("偏好简短回复");
            assert_eq!(app.db.dm_prompt(11, 1)?, "偏好简短回复");
        } else if preference == "时段" {
            s.click("主动私信/调整").click("改时段");
            let data = support::fill(&s.screen.form, &["8", "20"]);
            s.act(5, data);
            assert_eq!(app.db.dm_reach(11)?.unwrap().from_hour, Some(8));
        } else {
            s.click("主动私信/调整").click(preference);
            assert_eq!(app.db.dm_reach(11)?.is_some(), preference != "关");
        }
        let answer = Completion {
            content: json!({"actions":[{"type":"reply","messages":["收到啦"]}]}).to_string(),
            ..Default::default()
        };
        assert!(matches!(
            s.e.finish(direct, Ok(answer.clone()), NOW + 1.)?,
            Step::Idle
        ));
        let Step::Send(mut out) = s.e.finish(public, Ok(answer), NOW + 1.)? else {
            panic!("修改私信偏好 {preference} 中断了乙服的回复")
        };
        assert!(matches!(
            s.e.next_send(&mut out)?,
            Some(Outgoing::Text { text, .. }) if text == "收到啦"
        ));
        s.e.acknowledge(&mut out, true)?;
        assert_eq!(app.db.record_turns(200)?.len(), 2);
        assert!(app.db.record_turns(900)?.is_empty());
    }
    Ok(())
}

/// 时段和档位分开改，一边改不动另一边。清空私信记录只清聊天。
#[test]
fn reach_hours_news_and_history_are_changed_one_at_a_time() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "不在面板上展示的原文")?;
    app.memory.dm_add(11, "保密", true, "user", NOW)?;
    let mut s = app.session()?;
    s.open().click("主动私信/调整");
    for (name, (_, (low, high, least, most))) in ["低", "中", "高"].iter().zip(REACH_LEVELS) {
        s.sees(&format!(
            "{name}：{low}～{high} 小时没找它就来，一天最多 {least}～{most} 次"
        ));
    }
    assert!(
        !support::buttons(&s.screen.shown)
            .iter()
            .any(|b| b.1 == "改时段")
    );
    s.click("低").click("改时段");
    let hours = |s: &mut Session<'_>, from: &str, until: &str| {
        let data = support::fill(&s.screen.form, &[from, until]);
        s.act(5, data);
    };
    hours(&mut s, "22", "2");
    assert_eq!(s.notice(), "✅ 时段改成了：只在 22 点到第二天 2 点之间");
    s.click("高");
    let reach = app.db.dm_reach(11)?.unwrap();
    assert_eq!(
        (&*reach.level, reach.from_hour, reach.until_hour),
        ("high", Some(22), Some(2))
    );
    s.click("改时段");
    let chosen = |s: &Session<'_>, n: usize| {
        let options = s.screen.form["data"]["components"][n]["component"]["options"].clone();
        let all = options.as_array().unwrap().iter();
        all.filter(|o| o["default"] == true)
            .map(|o| o["value"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (chosen(&s, 0), chosen(&s, 1)),
        (vec![json!("22")], vec![json!("2")])
    );
    hours(&mut s, "7", "7");
    assert_eq!(s.notice(), "✅ 时段改成了：全天");
    let reach = app.db.dm_reach(11)?.unwrap();
    assert_eq!((reach.from_hour, reach.until_hour), (None, None));
    hours(&mut s, "24", "7");
    assert!(s.notice().contains("没改"));
    app.db.set_interest(900, "天文", "chat", NOW)?;
    app.db.set_interest(901, "别人的", "chat", NOW)?;
    s.click("关");
    assert!(app.db.dm_reach(11)?.is_none());
    assert!(app.db.interests(900)?.is_empty() && app.db.interests(901)?.len() == 1);
    hours(&mut s, "7", "9");
    assert!(s.notice().contains("主动私信还关着"));

    s.click("‹ 返回").click("更新公告/关掉");
    assert!(app.db.announce_off(11)?);
    s.click("更新公告/打开");
    assert!(!app.db.announce_off(11)?);

    s.direct = true;
    s.open().click("清空私信记录");
    s.sees("长期记忆、人设卡、私信记忆和个人提示词也都还在");
    s.now += 901.;
    s.click("确认清空");
    assert!(s.notice().contains("确认得太晚了"));
    assert_eq!(s.effect, Effect::None);
    s.click("清空私信记录").click("确认清空");
    assert_eq!(
        (s.notice().as_str(), s.effect),
        ("✅ 私信聊天记录清空了", Effect::Wiped)
    );
    assert!(app.memory.dm_get(11, 1)?.is_some());
    assert!(!app.db.dm_prompt(11, 1)?.is_empty());
    assert!(!s.text().contains("不在面板上展示的原文"));
    Ok(())
}

/// 主动私信开着却发不出去、私信用的服务器用不了了：首页直接写原因，和接下来会怎样。
#[test]
fn the_home_page_says_why_nothing_can_be_sent_and_what_happens_next() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    let clear = |s: &Session<'_>| {
        let all = support::buttons(&s.screen.shown);
        all.iter().any(|b| b.1 == "清空私信记录")
    };
    s.open();
    assert!(!clear(&s), "还没私信过，没有可清的");
    s.click("主动私信/调整").click("低");
    s.sees("⚠️ 你还没私信过它，主动私信发不出来");
    s.open().sees("⚠️ 你还没私信过它，主动私信发不出来");
    app.db.switch_dm(900, 11, 1)?;
    s.open();
    assert!(!s.text().contains("⚠️"), "{}", s.text());
    s.sees("今天私信花了 $0.0000 / $0.2");
    assert!(clear(&s));
    // 搬过家以后私信频道号变了：在新的那个里面清不到原来那个。
    s.direct = true;
    app.db.set_dm_home(11, 1, Some(899))?;
    assert!(!clear(s.open()));
    app.db.set_dm_home(11, 1, Some(900))?;
    s.direct = false;
    s.user = 99;
    app.db.switch_dm(901, 99, 1)?;
    s.open().sees("今天私信花了 $0.0000，你是主人，没有上限");
    s.user = 11;

    // 原来那个服务器不在可用的里面。
    s.guilds = Some(vec![(2, "乙服".into())]);
    let next = "下次私信时会改用「乙服」，私信聊天记录会清空，也可以现在就自己选。";
    s.open()
        .sees(&format!("⚠️ 它已经不在私信原来用的那个服务器里了。{next}"));
    s.sees("**私信用的服务器**：要换一个");
    let place = ChannelPlace {
        guild_id: 1,
        name: "大厅".into(),
        public: true,
        ..Default::default()
    };
    s.e.set_place(10, place, "甲服")?;
    s.open()
        .sees(&format!("⚠️ 你已经不在私信原来用的「甲服」里了。{next}"));
    s.e.settings
        .set(Scope::Guild(1), "dm", &json!("关"))
        .unwrap();
    s.open()
        .sees(&format!("⚠️ 私信原来用的「甲服」现在关掉了私信。{next}"));
    s.sees("⚠️ 私信用的那个服务器关掉了私信，主动私信发不出来");
    s.guilds = Some(vec![]);
    s.open()
        .sees("现在没有别的你和它都在、开着私信的服务器，私信暂时聊不了。");
    // 一时查不到：不说不在了，也不催着换。
    s.guilds = None;
    s.open()
        .sees("**私信用的服务器**：「甲服」\n-# 暂时查不到你还在不在那里");
    assert!(!s.text().contains("⚠️"), "{}", s.text());
    Ok(())
}

#[test]
fn the_guide_lists_what_is_on_the_panel() -> Test {
    let app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.memory.dm_add(11, "下周考试", false, "user", NOW)?;
    support::check_guide("/ds", &app.session()?.open().screen.shown);
    Ok(())
}

/// 私信里聊的事会在哪里被提起，面板上一直写着。
#[test]
fn the_home_page_always_says_where_dm_topics_may_come_up() -> Test {
    let mut app = App::new()?;
    app.db.switch_dm(900, 11, 1)?;
    app.session()?
        .open()
        .sees("其余的在服务器里叫它时也可能被提起");
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    let mut s = app.session()?;
    s.open().sees("组里别的服务器也可能提起私信里聊过的事");
    assert!(!s.text().contains("由所有服务器共用"));
    drop(s);
    app.cfg.bot.shared_cards = true;
    app.session()?.open().sees("你的人设卡由所有服务器共用");
    Ok(())
}

#[test]
fn a_plain_reply_never_pings_and_fits_one_message() {
    let text = reply(format!("@everyone <@123> {}", "🙂".repeat(3000)));
    let content = text["data"]["content"].as_str().unwrap();
    assert_eq!(content.chars().count(), 2000);
    assert_eq!(text["data"]["allowed_mentions"]["parse"], json!([]));
}
