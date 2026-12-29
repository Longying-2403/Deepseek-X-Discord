//! /dsadmin 面板：从 Discord 交互到三个本地库。所有测试只接收模拟事件，照着面板上的字去点。
use dsbot::{
    config::{AppConfig, Level, PRESETS, SPECS, check_range},
    discord::{
        admin::{Admin, AdminInput},
        commands::{Context, parse},
    },
    engine::Engine,
    files::MemeLibrary,
    models::{ChannelPlace, Usage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store, reminders::Reminder, usage::UsageRecord},
};
use serde_json::{Value, json};
use std::collections::HashSet;

#[path = "panel/support.rs"]
mod support;

const NOW: f64 = 1_790_000_000.;
type Test = rusqlite::Result<()>;

struct App {
    db: Store,
    memory: MemoryStore,
    cards: CardStore,
    cfg: AppConfig,
    guild: Value,
    _temp: tempfile::TempDir,
}

/// 一个管理员开着的面板。click、choose、submit 照着面板上的字操作。
struct Session<'a> {
    app: &'a App,
    e: Engine<'a>,
    admin: Admin,
    guild: Value,
    now: f64,
    id: u64,
    channel: &'static str,
    /// 现在看到的面板，和刚弹出来的框。
    shown: Value,
    form: Value,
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
            guild: json!({"id":"1","name":"测试服","channels":[
                {"id":"12","type":4,"name":"闲聊区","position":1},{"id":"10","type":0,"parent_id":"12","permission_overwrites":[]},
                {"id":"14","type":5,"permission_overwrites":[{"id":"33","type":1,"deny":"2048","allow":"0"}]},
                {"id":"15","type":0,"permission_overwrites":[]}],
                "threads":[{"id":"13","type":11,"parent_id":"10"}],
                "members":[{"user":{"id":"33"},"roles":["17"]}],
                "roles":[{"id":"1","permissions":"1024"},{"id":"17","permissions":"2048"}]}),
            _temp: tmp,
        })
    }

    fn session(&self) -> rusqlite::Result<Session<'_>> {
        let e = Engine::new(&self.db, &self.cfg, None)?;
        Ok(Session {
            app: self,
            e: e.with_memory(&self.cards, &self.memory, NOW)?,
            admin: Admin::default(),
            guild: self.guild.clone(),
            now: NOW,
            id: 100,
            channel: "10",
            shown: Value::Null,
            form: Value::Null,
        })
    }

    fn library(&self) -> MemeLibrary {
        let cfg = &self.cfg;
        MemeLibrary::new(
            &cfg.bot.meme_dir,
            &cfg.bot.server_meme_dir,
            cfg.engine.image_max_bytes,
        )
    }

    fn remind(&self, guild: i64, dm: bool, private: bool, text: &str, after: f64) -> i64 {
        let reminder = Reminder {
            id: 0,
            owner_id: 11,
            owner_name: "甲*".into(),
            guild_id: guild,
            channel_id: 10,
            dm,
            private,
            targets: vec![(12, "乙".into())],
            text: text.into(),
            say: None,
            due_at: NOW + after,
            created_at: NOW,
            status: "set".into(),
        };
        self.db.add_reminder(&reminder).unwrap()
    }
}

impl Session<'_> {
    fn event(&self, kind: u64, data: Value) -> Value {
        let mut event = json!({"type":kind,"id":"100","application_id":"33","guild_id":"1",
            "channel_id":self.channel,"member":{"user":{"id":"11","username":"甲"},"permissions":"32"},"data":data});
        if kind != 2 {
            event["message"] = json!({"id":"900","flags":32832});
        }
        event
    }

    /// 直接交给分派器，不改现在看到的面板。
    fn run(&mut self, mut event: Value) -> Value {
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
        let input = AdminInput {
            event: &event,
            guild: &self.guild,
        };
        let out = self.admin.handle(&i, &mut self.e, &ctx, input).unwrap();
        if out["data"]["content"].is_string() {
            assert_eq!(out["data"]["flags"], 64);
            assert_eq!(out["data"]["allowed_mentions"]["parse"], json!([]));
        } else {
            support::check(&out);
        }
        out
    }

    fn act(&mut self, kind: u64, data: Value) -> &mut Self {
        let event = self.event(kind, data);
        let out = self.run(event);
        assert!(out["data"]["content"].is_null(), "没有回到面板：{out}");
        if out["type"] == 9 {
            self.form = out;
        } else {
            self.shown = out;
        }
        self
    }

    fn open(&mut self) -> &mut Self {
        self.act(2, json!({"name":"dsadmin"}));
        assert_eq!(self.shown["type"], 4);
        self
    }

    fn click(&mut self, name: &str) -> &mut Self {
        let button = support::button(&self.shown, name);
        assert_ne!(button["disabled"], true, "「{name}」点不了");
        let data = support::press(button["custom_id"].as_str().unwrap());
        self.act(3, data)
    }

    fn choose(&mut self, label: &str) -> &mut Self {
        let (id, value) = support::option(&self.shown, label);
        let data = support::pick(id, value);
        self.act(3, data)
    }

    fn submit(&mut self, text: &str) -> &mut Self {
        let data = support::fill(&self.form, &[text]);
        self.act(5, data)
    }

    fn text(&self) -> String {
        support::text(&self.shown)
    }

    /// 首页或单项页上，标题下面那几句“刚改了什么”。
    fn notice(&self) -> String {
        let parts = self.shown["data"]["components"][0]["components"][0]["content"].clone();
        let (_, notice) = parts.as_str().unwrap().split_once('\n').unwrap();
        notice.to_owned()
    }

    fn sees(&self, part: &str) {
        assert!(
            self.text().contains(part),
            "缺少「{part}」：\n{}",
            self.text()
        );
    }
}

#[test]
fn outsiders_and_forged_buttons_change_nothing() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open();
    let on = support::button(&s.shown, "允许回应/关掉")["custom_id"].clone();
    let press = s.event(3, support::press(on.as_str().unwrap()));

    // 没有管理权限的，在解析那一步就挡住。
    let mut nobody = press.clone();
    nobody["member"]["permissions"] = "0".into();
    assert!(parse(&nobody, None, None).is_err());
    let mut bare = s.event(2, json!({"name":"dsadmin"}));
    bare["member"]["permissions"] = "16".into();
    assert!(parse(&bare, None, None).is_err());
    // 频道、服务器对不上的，不碰任何设置。
    for (key, value) in [("channel_id", "997"), ("guild_id", "2")] {
        let mut foreign = press.clone();
        foreign[key] = value.into();
        let out = s.run(foreign);
        assert!(out["data"]["content"].as_str().unwrap().contains("权限"));
    }
    assert!(s.e.settings.overrides(Scope::Channel(997)).is_empty());
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());

    // 编号被改过的按钮：不归管理员改的参数、不存在的页面、上一版面板的按钮，都当过期。
    for id in [
        "p8admin:c:put:links:off",
        "p8admin:c:set:daily_budget_usd:9",
        "p8admin:c:put:persona:x",
        "p8admin:c:set:enabled",
        "p8admin:c:item:胡说",
        "p8admin:c:ask:links",
        "p8admin:c:pace:9",
        "p8admin:c:rm:1",
        "p8admin:c",
        "p8admin:page:123",
        "p8admin:clear:123",
    ] {
        let event = s.event(3, support::press(id));
        let out = s.run(event);
        let text = out["data"]["content"].as_str().unwrap_or_default();
        assert!(text.contains("过期"), "{id} → {out}");
    }
    for key in ["links", "persona"] {
        let id = format!("p8admin:c:fill:{key}");
        let text = json!({"type":4,"custom_id":"text","value":"all"});
        let stray = json!({"custom_id":id,"components":[{"type":18,"component":text}]});
        let stray = s.event(5, stray);
        assert!(s.run(stray)["data"]["content"].is_string(), "{key}");
    }
    for scope in [Scope::Channel(10), Scope::Guild(1), Scope::Global] {
        assert!(s.e.settings.overrides(scope).is_empty());
    }
    assert_eq!(app.memory.count(1)?, 0);
    Ok(())
}

/// 从首页开始，把每个画面上的每个按钮、每个选项都点一遍，弹窗也都交一次。
#[test]
fn every_button_and_option_answers_within_discords_limits() -> Test {
    let app = App::new()?;
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    for n in 0..45 {
        let origin = if n % 9 == 0 { 2 } else { 1 };
        let text = format!("第{n}件 *事* {}", "长".repeat(n * 4));
        app.memory.add(-1, &text, "command", NOW, Some(origin))?;
    }
    for n in 0..30 {
        let kind = ["manual", "auto", "blocked"][n % 3];
        app.db.set_interest(10, &format!("话题_{n}"), kind, NOW)?;
        app.remind(1, false, false, &"出门带伞".repeat(n), 60. * n as f64 + 60.);
    }
    let library = app.library();
    for n in 0..60 {
        let name = format!("猫猫_叹气*第{n}张");
        library.add(1, &name, b"GIF89a0123456789").unwrap();
    }
    app.db.set_announce_channel(1, Some(15))?;
    let mut s = app.session()?;
    neighbour(&mut s)?;
    s.open();

    let mut seen = HashSet::new();
    let mut todo = everything(&s.shown);
    let mut views = HashSet::new();
    while let Some(data) = todo.pop() {
        let id = data["custom_id"].as_str().unwrap().to_owned();
        // 存图、删图要排队在后台做，在 discord_runtime 里测。
        if id.contains(":img-del:") || !seen.insert(data.to_string()) {
            continue;
        }
        let event = s.event(3, data);
        let out = s.run(event);
        assert!(out["data"]["content"].is_null(), "{id} → {out}");
        views.insert(id.split(':').nth(2).unwrap().to_owned());
        if out["type"] == 9 {
            if out["data"]["components"][0]["component"]["type"] == 4 {
                for text in ["7", ""] {
                    let event = s.event(5, support::fill(&out, &[text]));
                    let after = s.run(event);
                    assert!(after["data"]["content"].is_null(), "{id} → {after}");
                }
            }
        } else {
            todo.extend(everything(&out));
        }
    }
    for view in [
        "home",
        "go",
        "at",
        "more",
        "item",
        "set",
        "put",
        "pace",
        "ask",
        "role",
        "mem",
        "mem-pick",
        "mem-add",
        "mem-del",
        "mem-clear",
        "int",
        "int-pick",
        "int-add",
        "int-del",
        "rem",
        "rem-pick",
        "rem-del",
        "img",
        "img-pick",
        "img-add",
        "news",
        "news-here",
        "news-off",
        "area",
        "info",
        "wipe",
        "sure",
    ] {
        assert!(views.contains(view), "没有点到 {view}");
    }
    assert!(seen.len() > 500, "{}", seen.len());
    Ok(())
}

/// 管理员能改的每一项都在选单里，选项上写着现在的值；点开看得到说明。
#[test]
fn the_menu_lists_every_admin_setting_with_its_current_value() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open();
    let home = s.shown.clone();
    for spec in SPECS {
        let found: Vec<_> = support::options(&home)
            .into_iter()
            .filter(|(_, o)| o["value"] == spec.key)
            .map(|(_, o)| o["label"].as_str().unwrap().to_owned())
            .collect();
        if spec.level != Level::Admin {
            assert!(found.is_empty(), "{}", spec.label);
            continue;
        }
        let [label] = &found[..] else {
            panic!("选单里没有 {}", spec.label)
        };
        assert!(
            label.starts_with(spec.label) && label.contains('：'),
            "{label}"
        );
        s.shown = home.clone();
        s.choose(label);
        if spec.key == "persona" {
            s.sees("写它是谁、什么性格");
        } else {
            let help: String = spec.help.chars().take(12).collect();
            s.sees(&help);
            s.sees("现在：**");
        }
    }
    let labels = |s: &Session<'_>| {
        (support::options(&s.shown).iter())
            .map(|(_, o)| o["label"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let has = |labels: &[String], name: &str| labels.iter().any(|l| l == name);
    s.shown = home;
    assert!(has(&labels(&s), "私信（全服务器）：开"));
    assert!(has(&labels(&s), "冒泡：关"));
    s.choose("改动的范围：全服务器");
    assert!(has(&labels(&s), "私信：开"));
    assert!(has(&labels(&s), "冒泡（本频道）：关"));
    // 首页的冒泡只在看本频道时出现，档位的说明和真正的间隔一致。
    assert!(!s.text().contains("**冒泡**"));
    s.choose("主动发言：关");
    for (name, minutes, _) in PRESETS {
        let (low, high) = check_range(*minutes);
        s.sees(&format!("{name}：平时每 {low}～{high} 分钟看一眼"));
    }
    Ok(())
}

#[test]
fn settings_use_real_thread_ancestry_and_fixed_scopes() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    // 在帖子里打开，类别是它所在频道的类别。
    s.channel = "13";
    s.open().choose("改动的范围：本类别").click("允许回应/关掉");
    let category = Scope::Category(12);
    assert_eq!(s.e.settings.overrides(category)["enabled"], false);
    s.channel = "10";
    s.open().click("允许回应/打开");
    assert_eq!(s.e.settings.overrides(Scope::Channel(10))["enabled"], true);
    s.click("哪里会回应");
    assert_eq!(
        s.text(),
        "### 它会在哪里回应\n全服务器：✅ 允许（默认）\n类别「闲聊区」：🚫 禁止\n<#10>：✅ 允许\n-# 帖子跟着所在频道走；频道的设置优先于类别，类别优先于全服务器"
    );
    s.click("‹ 返回")
        .choose("允许回应")
        .click("跟着上一级（关）");
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    s.sees("现在：**关**（跟着本类别）");

    // 冒泡只能按频道开，私信这几项只有全服务器一级，不管面板选着哪个范围。
    s.open()
        .choose("改动的范围：全服务器")
        .choose("冒泡（本频道）")
        .click("低");
    s.open()
        .choose("改动的范围：本类别")
        .choose("私信记忆（全服务器）")
        .click("关");
    assert_eq!(s.e.settings.overrides(Scope::Channel(10))["bubble"], "low");
    assert_eq!(s.e.settings.overrides(Scope::Guild(1))["dm_memory"], false);
    assert!(support::options(&s.shown).is_empty(), "固定的范围不用选");
    s.click("默认（开）");
    assert!(s.e.settings.overrides(Scope::Guild(1)).is_empty());

    s.open().click("主动发言/调整").click("话痨");
    let channel = |s: &Session<'_>, key: &str| {
        let own = s.e.settings.overrides(Scope::Channel(10));
        own.get(key).cloned().unwrap_or_default()
    };
    assert_eq!(
        (channel(&s, "check_minutes"), channel(&s, "follow")),
        (json!(3), json!(true))
    );
    s.sees("✅ 本频道：节奏改成了「话痨」。主动发言还关着，打开以后才用得上");
    s.open()
        .choose("几分钟看一眼")
        .click("填个数字")
        .submit("0");
    s.sees("⚠️ 没改：「几分钟看一眼」不能小于 1");
    assert_eq!(channel(&s, "check_minutes"), 3);
    s.click("填个数字").submit(" 12 ");
    assert_eq!(channel(&s, "check_minutes"), 12);
    s.sees("现在：**12**（在这里设的，能填 1～720）");
    s.click("填个数字").submit("默认");
    assert!(channel(&s, "check_minutes").is_null());
    s.sees("✅ 本频道：「几分钟看一眼」不单独设了，现在是「5」");

    // 节奏改的是选中的那一级。这个频道自己设过的话，要说它没跟着变。
    s.open()
        .choose("改动的范围：全服务器")
        .click("主动发言/调整");
    s.click("安静");
    let whole = s.e.settings.overrides(Scope::Guild(1));
    assert_eq!(
        (&whole["check_minutes"], &whole["follow"]),
        (&json!(10), &json!(false))
    );
    assert!(channel(&s, "check_minutes").is_null());
    s.sees("✅ 全服务器：节奏改成了「安静」");
    s.sees("不过 <#10> 还是「自定义」，因为它自己单独设过。");
    s.choose("改动的范围：本频道").click("话痨");
    assert!(!s.text().contains("不过"));
    s.open().choose("聊起来就跟着").click("跟着上一级（关）");
    s.open()
        .choose("改动的范围：全服务器")
        .click("主动发言/调整");
    s.click("普通");
    s.sees("不过 <#10> 还是「话痨」，因为它自己单独设过。");
    Ok(())
}

/// 改完说清楚改了哪一级；这个频道有更具体的设置时，也要说它没跟着变。
#[test]
fn changes_say_which_level_and_warn_when_nothing_will_happen() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open().click("允许回应/关掉");
    assert_eq!(s.notice(), "✅ 本频道：「允许回应」改成了「关」");
    s.sees("**允许回应**：关\n-# 这里的消息它完全不看 · 在这里设的");
    s.click("主动发言/调整").click("开");
    assert_eq!(
        s.notice(),
        "✅ 本频道：「主动发言」改成了「开」\n⚠️ 但这个频道没开「允许回应」，它不会说话。"
    );
    // 蓝色的是现在设着的那个。
    let style = |s: &Session<'_>, name| support::button(&s.shown, name)["style"].clone();
    assert_eq!((style(&s, "开"), style(&s, "关")), (json!(1), json!(2)));
    s.open().choose("改动的范围：本类别").click("主动发言/调整");
    s.sees("现在：**关**（默认）");
    s.click("开");
    s.sees("现在：**开**（在这里设的）");
    s.click("‹ 返回");
    s.sees("**主动发言**：开，普通");
    s.open()
        .choose("改动的范围：全服务器")
        .click("允许回应/关掉");
    assert_eq!(
        s.notice(),
        "✅ 全服务器：「允许回应」改成了「关」\n现在是白名单模式：到要用的频道里打开「允许回应」，或者把范围换成本类别，放开整个区。"
    );
    s.sees("白名单：只在单独打开的频道、类别里回应 · 在这里设的");

    // 频道自己设过的，比全服务器优先。
    s.open().choose("发图").click("关");
    s.click("‹ 返回")
        .choose("改动的范围：全服务器")
        .choose("发图")
        .click("开");
    assert_eq!(
        s.notice(),
        "✅ 全服务器：「发图」改成了「开」\n不过 <#10> 还是「关」，因为它自己单独设过。"
    );
    s.choose("改动的范围：本频道").click("跟着上一级（开）");
    assert_eq!(s.notice(), "✅ 本频道：「发图」不单独设了，现在是「开」");
    s.sees("现在：**开**（跟着全服务器）");

    // 别名：能填、能清空；全服务器有、本频道不要时，要记下一份空的。
    s.open().choose("改动的范围：全服务器").choose("别名");
    s.click("修改").submit("DS,小*D");
    assert_eq!(s.notice(), "✅ 全服务器：「别名」改成了「DS,小\\*D」");
    s.choose("改动的范围：本频道").click("修改");
    assert_eq!(
        s.form["data"]["components"][0]["component"]["value"],
        "DS,小*D"
    );
    s.submit("");
    assert_eq!(s.e.settings.overrides(Scope::Channel(10))["aliases"], "");
    s.choose("改动的范围：全服务器").click("修改").submit("");
    assert!(
        !s.e.settings
            .overrides(Scope::Guild(1))
            .contains_key("aliases")
    );

    let mut private = public("密室");
    private.public = false;
    s.e.set_place(10, private, "测试服")?;
    s.open()
        .choose("改动的范围：全服务器")
        .choose("记忆共享")
        .click("开");
    s.sees("私密频道就算在这个范围里也不会把内容分享出去");
    s.sees("🔒 这是私密频道，这里的内容不会分享出去");
    s.open().click("冒泡/调整").click("中");
    s.sees("它会从这里的聊天里看大家对什么感兴趣");
    s.sees("冒泡：中 · 安静");
    Ok(())
}

/// 按钮编号里写全了要做什么：Bot 重启以后，旧面板照样能用。
#[test]
fn an_open_panel_survives_a_restart_and_follows_the_channel() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open().choose("改动的范围：本类别");
    let old = s.shown.clone();
    s.admin = Admin::default();
    s.click("允许回应/关掉");
    assert_eq!(
        s.e.settings.overrides(Scope::Category(12))["enabled"],
        false
    );

    // 频道换了类别：旧面板上写着“本类别”的按钮，不能改到新的类别去。
    s.guild["channels"][0]["id"] = "16".into();
    s.guild["channels"][1]["parent_id"] = "16".into();
    s.shown = old;
    s.click("主动发言/调整");
    assert!(s.notice().contains("没有改动：这个频道换了类别"));
    s.sees("测试服 · <#10>");
    let form = {
        s.open().click("人设/修改").click("给本类别单独写一份");
        s.form.clone()
    };
    s.guild["channels"][1]["parent_id"] = Value::Null;
    s.form = form;
    s.submit("新的");
    assert!(s.notice().contains("没有改动：这个频道换了类别"));
    for category in [12, 16] {
        let own = s.e.settings.overrides(Scope::Category(category));
        assert!(!own.contains_key("proactive") && !own.contains_key("persona"));
    }
    // 没有类别的频道，不出现“本类别”。
    s.open();
    let labels: Vec<_> = support::options(&s.shown)
        .iter()
        .map(|(_, o)| o["label"].to_string())
        .collect();
    assert!(!labels.iter().any(|l| l.contains("本类别")), "{labels:?}");
    Ok(())
}

#[test]
fn persona_is_edited_per_level_and_unchanged_text_keeps_following() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open();
    s.sees("**人设**：默认的");
    s.click("人设/修改");
    s.sees("<#10> 现在用的是**默认的**人设");
    s.click("给全服务器写一份");
    let field = &s.form["data"]["components"][0];
    assert!(field["description"].as_str().unwrap().contains("默认人设"));
    s.submit(" 安静 ");
    assert_eq!(
        s.notice(),
        "✅ 全服务器：人设已更新，下一轮对话生效。\n改动比较大的话，可以回首页点「清空记忆」，让它不受之前说话风格的影响。"
    );
    assert_eq!(s.e.settings.overrides(Scope::Guild(1))["persona"], "安静");
    let (_, entry) = app.db.last_persona_change(&[Scope::Guild(1)])?.unwrap();
    assert_eq!(entry.by_user, 11);
    assert_eq!(entry.new.as_deref(), Some("安静"));

    // 框里先放着上一级的内容，原样交回来就还是沿用。
    s.click("给本频道单独写一份");
    let field = &s.form["data"]["components"][0];
    assert_eq!(field["component"]["value"], "安静");
    assert!(
        field["description"]
            .as_str()
            .unwrap()
            .contains("沿用上一级")
    );
    let form = s.form.clone();
    s.submit("安静");
    assert!(s.notice().contains("本频道：沿用上一级的人设"));
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    // 框开着的时候上一级改了：交回来的旧内容不能存成这个频道单独的一份。
    s.click("改全服务器的").submit("热闹");
    s.form = form;
    s.submit("安静");
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    s.sees("> 热闹");

    s.click("给本频道单独写一份").submit("只说短句");
    assert_eq!(
        s.e.settings.overrides(Scope::Channel(10))["persona"],
        "只说短句"
    );
    s.sees("<#10> 现在用的是**本频道单独的**人设（4 字）：\n> 只说短句");
    s.click("改本频道的").submit("");
    assert!(s.e.settings.overrides(Scope::Channel(10)).is_empty());
    s.click("改全服务器的").submit("");
    assert!(s.e.settings.overrides(Scope::Guild(1)).is_empty());
    assert!(s.notice().contains("用的是默认人设"));
    // 很长的人设在面板上只显示开头，编辑框里是全文。
    s.click("给全服务器写一份").submit(&"长".repeat(4000));
    s.sees("（4000 字）");
    s.click("改全服务器的");
    let value = s.form["data"]["components"][0]["component"]["value"].clone();
    assert_eq!(value.as_str().unwrap().chars().count(), 4000);
    Ok(())
}

#[test]
fn clearing_needs_a_fresh_confirmation_from_the_same_person() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    s.open()
        .click("长期记忆")
        .click("添加")
        .submit("  甲   乙 ");
    let m = app.memory.get(-1, 1)?.unwrap();
    assert_eq!((m.text.as_str(), m.origin), ("甲 乙", Some(1)));

    // 确认的这段时间里组变了：要清空的已经不是刚才说的那些，重新确认。
    s.click("全部清空");
    s.sees("确定要清空整个服务器组共用的全部 1 条长期记忆吗？");
    app.db.join_group(3, -1, NOW + 1.)?;
    s.click("确认清空");
    s.sees("没有清空：服务器组刚变过");
    s.click("全部清空");
    s.now += 60.;
    s.click("确认清空");
    s.sees("没有清空：超过 60 秒没确认");
    // 别人拿不走这次确认。
    s.open().click("长期记忆 1").click("全部清空");
    let id = support::button(&s.shown, "确认清空")["custom_id"].clone();
    let mut other = s.event(3, support::press(id.as_str().unwrap()));
    other["member"]["user"]["id"] = "22".into();
    s.run(other);
    assert_eq!(app.memory.count(-1)?, 1);
    s.click("确认清空");
    s.sees("✅ 已清空长期记忆（1 条）");
    assert_eq!(app.memory.count(-1)?, 0);
    // 一次确认只管一次。
    app.memory.add(-1, "新记忆", "command", s.now, Some(1))?;
    let again = s.event(3, support::press(id.as_str().unwrap()));
    s.run(again);
    assert_eq!(app.memory.count(-1)?, 1);

    // 清空聊天记录也先问一声，长期记忆还在。
    s.open().click("清空记忆");
    s.sees("Discord 上的消息不会删");
    s.click("‹ 不清空，返回")
        .click("清空记忆")
        .click("确认清空");
    s.sees("✅ 已清空本频道的对话记录和摘要");
    assert_eq!(app.memory.count(-1)?, 1);
    // 开着面板的时候别处已经清空了，不用再问。
    s.click("长期记忆 1");
    app.memory.clear(-1)?;
    s.click("全部清空");
    s.sees("目前没有长期记忆。");
    Ok(())
}

#[test]
fn memories_are_paged_added_and_deleted_only_when_unchanged() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.memory_max_entries = 17;
    for _ in 0..15 {
        app.memory
            .add(1, &"词".repeat(190), "command", NOW, Some(1))?;
    }
    app.memory.add(2, "外服词条", "command", NOW, Some(2))?;
    let mut s = app.session()?;
    s.open().click("长期记忆 15");
    s.sees("### 长期记忆 · 15 / 17 条\n(1) 词");
    s.sees("\n-# 第 1 / 2 页");
    assert_eq!(support::button(&s.shown, "上一页")["disabled"], true);
    s.click("下一页");
    s.sees("(15)");
    assert_eq!(support::button(&s.shown, "下一页")["disabled"], true);
    assert!(!s.text().contains("外服词条") && !s.text().contains("(1) "));
    // 点开、删掉以后回到原来那一页。
    s.choose("(15)");
    s.sees(&"词".repeat(190));
    let stale = s.shown.clone();
    s.click("删掉这条");
    s.sees("✅ 已删掉第 15 条");
    s.sees("第 2 / 2 页");
    s.shown = stale;
    s.click("删掉这条");
    s.sees("这一条已经不在了，或者刚刚变过");
    // 编号还是那个编号，内容已经不是刚才看到的：不删。
    s.choose("(14)");
    app.memory.edit(1, 14, "后来改的", "command", NOW)?;
    s.click("删掉这条");
    s.sees("这一条已经不在了，或者刚刚变过");
    assert_eq!(app.memory.get(1, 14)?.unwrap().text, "后来改的");
    let no = app.memory.add(1, "后来记的", "command", NOW, Some(1))?;

    s.open()
        .click("长期记忆 15")
        .click("添加")
        .submit("  周五   开黑 ");
    s.sees(&format!("✅ 已记下第 {} 条", no + 1));
    s.sees("周五 开黑");
    s.click("添加").submit(&"字".repeat(201));
    s.sees("⚠️ 没记：要有内容，一条最多 200 字");
    s.click("添加").submit("第十七条");
    s.click("添加").submit("放不下的");
    s.sees("⚠️ 没记：已经满了（现在 17 条，最多 17 条），先删掉 1 条才能再记。");
    assert_eq!((app.memory.count(1)?, app.memory.count(2)?), (17, 1));
    s.click("‹ 返回")
        .choose("长期记忆：开")
        .choose("改动的范围：全服务器")
        .click("关");
    s.click("‹ 返回").click("长期记忆 17");
    s.sees("⚠️ 这个服务器关掉了长期记忆");
    Ok(())
}

#[test]
fn a_long_entry_is_cut_in_the_list_and_whole_when_opened() -> Test {
    let app = App::new()?;
    let long = "长".repeat(400);
    app.memory.add(1, &long, "command", NOW, Some(1))?;
    let mut s = app.session()?;
    s.open().click("长期记忆 1");
    s.sees("长…");
    assert!(!s.text().contains(&long));
    s.choose("(1)");
    s.sees(&long);
    Ok(())
}

#[test]
fn a_full_shared_memory_says_what_to_do() -> Test {
    let mut app = App::new()?;
    app.cfg.engine.memory_max_entries = 2;
    for text in ["甲事", "乙事", "丙事"] {
        app.memory.add(1, text, "command", NOW, Some(1))?;
    }
    let mut s = app.session()?;
    s.open().click("长期记忆 3");
    assert_eq!(
        s.text(),
        "### 长期记忆 · 3 / 2 条\n⚠️ 超过上限了：删到 1 条以内才能再记新的。整理记忆时它会合并、删掉旧的，也可以在这里删几条。\n(1) 甲事\n(2) 乙事\n(3) 丙事"
    );
    s.choose("(2)").click("删掉这条");
    assert!(app.memory.get(1, 2)?.is_none());
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    neighbour(&mut s)?;
    for origin in [1, 2] {
        app.memory.add(-1, "组里的", "command", NOW, Some(origin))?;
    }
    s.open().click("长期记忆 2");
    s.sees("这个服务器和「隔壁\\*服」连成了一组");
    s.sees("⚠️ 记满了");
    s.sees("(2) 组里的（「隔壁\\*服」记的）");
    s.choose("(2)");
    s.sees("-# 「隔壁\\*服」记的");
    Ok(())
}

#[test]
fn interests_belong_to_this_channel_and_guessed_ones_stay_blocked() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    app.db.set_interest(10, "咖啡", "auto", NOW)?;
    app.db.set_interest(15, "别处的", "manual", NOW)?;
    s.open().click("兴趣 1");
    s.sees("⚠️ 这个频道没开冒泡，现在用不上");
    s.sees("· 咖啡（它从聊天里看出来的）");
    assert!(!s.text().contains("别处的"));
    s.choose("咖啡").click("以后别搜这个");
    assert_eq!(app.db.interests(10)?[0].1, "blocked");
    s.choose("咖啡").click("可以搜了");
    assert!(app.db.interests(10)?.is_empty());
    s.click("添加").submit(" 显卡   价格 ");
    s.sees("✅ 已加上「显卡 价格」");
    assert_eq!(app.db.interests(10)?[0].1, "manual");
    let old = s.shown.clone();
    s.choose("显卡 价格").click("删掉");
    s.sees("还没有。");
    s.shown = old;
    s.choose("显卡 价格");
    s.sees("这一条已经不在了");
    assert_eq!(app.db.interests(15)?.len(), 1);
    // 有好几个的时候，点开、删掉的是选中的那个。
    for name in ["甲", "乙", "丙"] {
        app.db.set_interest(10, name, "manual", NOW)?;
    }
    s.open().click("兴趣 3").choose("乙");
    s.sees("### 兴趣 · 乙");
    s.click("删掉");
    s.sees("✅ 已删掉「乙」");
    let mut left: Vec<_> = (app.db.interests(10)?.into_iter()).map(|t| t.0).collect();
    left.sort();
    assert_eq!(left, ["丙", "甲"]);
    Ok(())
}

#[test]
fn guild_reminders_never_show_or_cancel_dm_private_or_foreign_entries() -> Test {
    let app = App::new()?;
    let late = app.remind(1, false, false, "晚一点", 600.);
    let early = app.remind(1, false, false, "早一点", 300.);
    let hidden = [
        app.remind(1, true, true, "私信", 300.),
        app.remind(1, false, true, "私人", 300.),
        app.remind(2, false, false, "其他服", 300.),
    ];
    let mut s = app.session()?;
    s.open().click("提醒 2");
    s.sees("### 这个服务器的提醒 · 2 / 30 条");
    let text = s.text();
    assert!(
        text.contains(" · <#10> · 甲\\* 设的 · 提醒乙：早一点"),
        "{text}"
    );
    assert!(text.find("早一点") < text.find("晚一点"));
    for text in ["私信里聊", "私人", "其他服"] {
        assert!(!s.text().contains(text));
    }
    // 编号改成看不到的那几条，也取消不了。
    for no in hidden {
        let event = s.event(3, support::press(&format!("p8admin:c:rem-del:{no}:0")));
        s.run(event);
        assert_eq!(app.db.reminder(no)?.unwrap().status, "set");
    }
    s.choose(&format!("({late})"));
    s.sees("提醒乙：晚一点");
    s.click("‹ 返回列表").choose(&format!("({early})"));
    s.sees("提醒乙：早一点");
    s.click("取消提醒");
    s.sees(&format!("✅ 已取消：({early}) "));
    assert_eq!(app.db.reminder(early)?.unwrap().status, "cancelled");
    assert_eq!(app.db.reminder(late)?.unwrap().status, "set");
    s.choose(&format!("({late})")).click("取消提醒");
    s.sees("现在没有。");
    Ok(())
}

#[test]
fn announcements_go_to_local_text_channels_with_send_rights() -> Test {
    let app = App::new()?;
    let mut s = app.session()?;
    s.open().click("公告频道");
    s.sees("现在：不收");
    assert!(!support::buttons(&s.shown).iter().any(|b| b.1 == "不收了"));
    let set = |s: &Session<'_>, cid: &str| {
        s.event(
            3,
            json!({"component_type":8,"custom_id":"p8admin:c:news-set","values":[cid]}),
        )
    };
    // 类别、帖子、别的服务器的、没有的，都不能选；能选的还要有发言权限。
    let foreign = json!({"id":"17","type":0,"guild_id":"2","permission_overwrites":[]});
    s.guild["channels"].as_array_mut().unwrap().push(foreign);
    let other = "⚠️ 没改：要选本服务器的文字频道或公告频道";
    for (cid, why) in [
        ("12", other),
        ("13", other),
        ("17", other),
        ("987", other),
        ("14", "⚠️ 没改：它在 <#14> 没有发言权限"),
    ] {
        let event = set(&s, cid);
        let text = support::text(&s.run(event));
        assert!(text.contains(why), "{cid}：{text}");
        assert_eq!(app.db.announce_channel(1)?, None);
    }
    let mut denied = set(&s, "10");
    denied["app_permissions"] = "1024".into();
    assert!(support::text(&s.run(denied)).contains("没有发言权限"));
    let mut unknown = set(&s, "15");
    unknown["application_id"] = Value::Null;
    assert!(support::text(&s.run(unknown)).contains("看不出它在 <#15> 能不能发言"));
    assert_eq!(app.db.announce_channel(1)?, None);
    let event = set(&s, "15");
    s.shown = s.run(event);
    s.sees("✅ 以后更新公告会发到 <#15>");
    assert_eq!(app.db.announce_channel(1)?, Some(15));
    let select = &s.shown["data"]["components"][0]["components"][2]["components"][0];
    assert_eq!(select["default_values"][0]["id"], "15");
    s.click("就发到这个频道");
    assert_eq!(app.db.announce_channel(1)?, Some(10));
    assert!(
        !support::buttons(&s.shown)
            .iter()
            .any(|b| b.1 == "就发到这个频道")
    );
    s.click("不收了");
    assert_eq!(app.db.announce_channel(1)?, None);
    // 设着的频道删掉以后，写进默认值会让 Discord 拒收整个面板。
    app.db.set_announce_channel(1, Some(987))?;
    s.open().click("公告频道");
    let select = &s.shown["data"]["components"][0]["components"][2]["components"][0];
    assert!(select["default_values"].is_null());
    Ok(())
}

#[test]
fn memes_are_listed_per_server_and_in_pages() -> Test {
    let app = App::new()?;
    let library = app.library();
    let gif = b"GIF89a0123456789";
    library.add(2, "别服的", gif).unwrap();
    for n in 10..40 {
        library.add(1, &format!("图{n}"), gif).unwrap();
    }
    std::fs::create_dir_all(&app.cfg.bot.meme_dir).unwrap();
    let shared = std::path::Path::new(&app.cfg.bot.meme_dir).join("通用_图.gif");
    std::fs::write(shared, gif).unwrap();
    let mut s = app.session()?;
    s.open().click("表情包 30");
    s.sees("**这个服务器的**：30 张\n图10、图11");
    s.sees("**通用的**：1 张\n通用\\_图");
    assert!(!s.text().contains("别服的") && !s.text().contains("图39"));
    assert!(!s.text().contains("关掉了发图"));
    s.click("下一页");
    s.sees("图39");
    s.sees("**通用的**：1 张，都在前面几页");
    s.choose("图39");
    s.sees("### 表情包 · 图39");
    support::button(&s.shown, "删掉这张");
    s.click("‹ 返回列表");
    s.sees("第 2 / 2 页");
    library.remove(1, "图38").unwrap();
    s.choose("图38");
    s.sees("这一条已经不在了");
    // 页数变少了，就看最后一页。
    let gone = s.event(3, support::press("p8admin:c:img:9"));
    s.shown = s.run(gone);
    s.sees("图39");
    // 和通用的同名：选单里那张删掉以后，不能点开通用的那张。
    library.add(1, "通用_图", gif).unwrap();
    s.open().click("表情包 30").click("下一页");
    library.remove(1, "通用_图").unwrap();
    s.choose("通用_图");
    s.sees("这一条已经不在了");
    // 通用的很多时，也要翻得到。
    for n in 10..120 {
        let path = std::path::Path::new(&app.cfg.bot.meme_dir).join(format!("共{n}.gif"));
        std::fs::write(path, gif).unwrap();
    }
    s.open().click("表情包 29").click("下一页").click("下一页");
    s.sees("第 3 / 3 页");
    s.sees("**这个服务器的**：29 张，都在前面几页");
    s.sees("通用\\_图");
    s.click("上传一张");
    let fields = s.form["data"]["components"].as_array().unwrap();
    assert_eq!(fields[0]["component"]["type"], 19);
    assert!(fields[0]["description"].as_str().unwrap().contains("8 MB"));
    s.open()
        .choose("发图")
        .click("关")
        .click("‹ 返回")
        .click("表情包 29");
    s.sees("⚠️ 这里关掉了发图，它不会发");
    Ok(())
}

/// 使用手册的表格里写着面板上有什么，名字和顺序都要对得上。
#[test]
fn the_guide_lists_what_is_on_the_panel() -> Test {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/guide.md");
    let guide = std::fs::read_to_string(path).unwrap();
    let table = guide.split("| 面板上的 | 作用 |").nth(1).unwrap();
    let written: Vec<_> = (table.lines().skip(2))
        .take_while(|line| line.starts_with('|'))
        .map(|line| line.split('|').nth(1).unwrap().trim().to_owned())
        .collect();

    let app = App::new()?;
    let mut s = app.session()?;
    s.open();
    let mut shown: Vec<_> = (s.text().lines())
        .filter_map(|line| Some(line.strip_prefix("**")?.split_once("**")?.0.to_owned()))
        .collect();
    assert!(
        s.shown
            .to_string()
            .contains(r#""placeholder":"要改哪一项""#)
    );
    shown.push("要改哪一项".into());
    // 每行右边的「关掉」「调整」「修改」不算，下面两排才是另外的页面。
    let pages = support::buttons(&s.shown)
        .into_iter()
        .filter(|b| b.0.is_empty());
    shown.extend(pages.map(|b| b.1.to_owned()));
    assert_eq!(written, shown);
    Ok(())
}

/// 面板上所有能点的：按钮，和每个选单的每个选项。
fn everything(answer: &Value) -> Vec<Value> {
    let buttons = (support::buttons(answer).into_iter())
        .filter(|(.., b)| b["disabled"] != true)
        .map(|(.., b)| support::press(b["custom_id"].as_str().unwrap()));
    let options = (support::options(answer).into_iter())
        .map(|(id, o)| support::pick(id, o["value"].as_str().unwrap()));
    buttons.chain(options).collect()
}

/// 让它知道组里另一个服务器叫什么。
fn neighbour(s: &mut Session<'_>) -> Test {
    let place = ChannelPlace {
        guild_id: 2,
        ..public("闲聊")
    };
    s.e.set_place(20, place, "隔壁*服")
}

fn public(name: &str) -> ChannelPlace {
    ChannelPlace {
        guild_id: 1,
        name: name.into(),
        public: true,
        ..Default::default()
    }
}

#[test]
fn status_covers_every_switch_and_explains_what_is_wrong() -> Test {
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
    s.open();
    assert!(!s.text().contains('⚠'));
    s.click("详细状态");
    for part in [
        "### <#10> 的详细状态",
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
        s.sees(part);
    }
    assert!(!s.text().contains("🔒 私密频道"));

    // 关掉区域、打开冒泡、花超预算：都要说出来，首页也看得到要紧的那句。
    s.click("‹ 返回").click("允许回应/关掉");
    s.click("冒泡/调整").click("中");
    s.e.settings
        .set(Scope::Guild(1), "daily_budget_usd", &json!(0.5))
        .unwrap();
    let mut private = public("密室");
    private.public = false;
    s.e.set_place(10, private, "测试服")?;
    s.open();
    s.sees("⚠️ 今天已超预算：只回应点名，不主动说话");
    s.click("详细状态").click("刷新");
    for part in [
        "🚫 这里没开「允许回应」（来自本频道）",
        "冒泡：中",
        "🔒 私密频道：这里聊的不会被自动整理",
        "⚠️ 今天已超预算",
    ] {
        s.sees(part);
    }
    // 连通了以后变成私密的：它不看这里的消息，首页就要说。
    let (here, there) = ((10, 1, "茶室"), (20, 2, "闲聊"));
    app.db.link_channels(here, there, NOW).unwrap();
    s.open();
    s.sees("⚠️ 这个频道现在不是公开频道：连通暂停");
    let last = s.event(3, support::press("p8admin:c:info:99"));
    s.shown = s.run(last);
    s.sees("今天本频道");
    Ok(())
}
