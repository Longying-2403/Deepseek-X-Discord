//! 使用与 Discord 相同的事件形状直接驱动分派器，无需客户端或凭据。
use dsbot::{
    config::{AppConfig, Level, PRESETS, REACH_LEVELS, SPECS, check_range},
    discord::commands::{Context, choices, control, global, manages, parse, personal, reply},
    engine::{Engine, Outgoing, Step, reminders::button_id},
    models::{ChannelInfo, ChannelPlace, Completion, IncomingMessage},
    settings::Scope,
    store::{CardStore, MemoryStore, Store, reminders::Reminder},
};
use serde_json::{Value, json};
type Test = rusqlite::Result<()>;
const NOW: f64 = 1_790_000_000.;

fn event(kind: u64, data: Value) -> Value {
    json!({"id":"10001","type":kind,"guild_id":"1","channel_id":"10",
        "member":{"nick":"甲","user":{"id":"11","username":"AAA"},"permissions":"32"},"data":data})
}
fn dm(command: &str, args: Value) -> Value {
    event(
        2,
        json!({"name":"ds-dm","options":[{"name":command,"type":1,"options":args}]}),
    )
}
fn private(mut event: Value) -> Value {
    event["guild_id"] = Value::Null;
    event["channel_id"] = "900".into();
    event["user"] = event["member"]["user"].take();
    event["member"] = Value::Null;
    event
}
fn submission(form: &Value, text: &str) -> Value {
    event(
        5,
        json!({"custom_id":form["data"]["custom_id"],"components":[{"type":18,"component":{"type":4,"custom_id":"text","value":text}}]}),
    )
}

struct App {
    db: Store,
    cards: CardStore,
    memory: MemoryStore,
    cfg: AppConfig,
    guilds: Vec<(u64, String)>,
}
impl App {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            db: Store::in_memory()?,
            cards: CardStore::in_memory()?,
            memory: MemoryStore::in_memory()?,
            cfg: AppConfig::default(),
            guilds: vec![(1, "甲服".into()), (2, "乙服".into())],
        })
    }
    fn engine(&self) -> rusqlite::Result<Engine<'_>> {
        Engine::new(&self.db, &self.cfg, Some(99))?.with_memory(&self.cards, &self.memory, NOW)
    }
    fn run(&self, e: &mut Engine<'_>, event: Value) -> rusqlite::Result<Value> {
        let i = parse(&event, Some(99), Some(2)).expect("有效交互");
        let ctx = Context {
            db: &self.db,
            cfg: &self.cfg,
            owner: Some(99),
            guilds: &self.guilds,
            now: NOW,
        };
        let r = personal(&i, e, &ctx)?.expect("个人命令");
        if r["type"] == 4 {
            assert_eq!(r["data"]["flags"], 64);
            assert_eq!(r["data"]["allowed_mentions"]["parse"], json!([]));
        }
        Ok(r)
    }
}

#[test]
fn command_scopes_and_both_card_modes_match_original_schema() {
    for shared in [false, true] {
        let commands = global(shared);
        let names = commands
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["dsadmin", "ds-rp", "ds-music", "ds-dm"]);
        assert_eq!(
            commands[1]["description"]
                .as_str()
                .unwrap()
                .contains("所有服务器共用"),
            shared
        );
        assert_eq!(
            commands[3]["options"][0]["description"]
                .as_str()
                .unwrap()
                .contains("人设卡"),
            !shared
        );
        let local = control(shared);
        assert_eq!(local.as_array().unwrap().len(), 1);
        assert_eq!(local[0]["name"], "dsowner");
        assert_eq!(
            local[0]["options"][4]["description"]
                .as_str()
                .unwrap()
                .contains("本来就共用"),
            shared
        );
    }
    assert!(!global(false).to_string().contains("本来就共用"));
}

/// 菜单里的选项写在 schema.json，参数写在 SPECS，两边要一起改。
#[test]
fn menus_list_every_admin_setting_and_the_real_intervals() {
    let menu = global(false);
    let find = |path: &[&str]| {
        path.iter().fold(json!({"options": menu}), |at, name| {
            let options = at["options"].as_array().unwrap();
            options.iter().find(|o| o["name"] == *name).unwrap().clone()
        })["choices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| [&c["name"], &c["value"]].map(|v| v.as_str().unwrap().to_owned()))
            .collect::<Vec<_>>()
    };
    let settings: Vec<_> = SPECS
        .iter()
        .filter(|s| matches!(s.level, Level::Admin))
        .filter(|s| !["enabled", "persona"].contains(&s.key)) // 用「区域」「人设」来改
        .map(|s| [s.label.to_owned(), s.key.to_owned()])
        .collect();
    assert_eq!(find(&["dsadmin", "设置", "参数"]), settings);
    let presets = find(&["dsadmin", "档位", "档位"]);
    assert_eq!(presets.len(), PRESETS.len());
    for ([label, value], (name, minutes, _)) in presets.iter().zip(PRESETS) {
        let (low, high) = check_range(*minutes);
        assert_eq!(value, name);
        assert!(label.contains(&format!("每 {low}～{high} 分钟")), "{label}");
    }
    let reach = find(&["ds-dm", "主动", "档位"]);
    for ([label, value], (code, (low, high, least, most))) in reach[1..].iter().zip(REACH_LEVELS) {
        assert_eq!(value, code);
        let hours = format!("{low}～{high} 小时没聊");
        let times = format!("一天最多 {least}～{most} 次");
        assert!(label.contains(&hours) && label.contains(&times), "{label}");
    }
}

#[test]
fn parses_every_registered_leaf_without_accepting_extra_fields() {
    fn visit(name: &str, opts: &Value, path: Vec<Value>, out: &mut Vec<Value>) {
        let children = opts.as_array().unwrap();
        if children
            .first()
            .is_some_and(|c| matches!(c["type"].as_u64(), Some(1 | 2)))
        {
            for item in children {
                let mut route = path.clone();
                route.push(json!({"name":item["name"],"type":item["type"]}));
                visit(name, &item["options"], route, out);
            }
            return;
        }
        let mut args = Vec::new();
        for opt in children {
            let sample = opt["choices"]
                .as_array()
                .map(|choices| choices[0]["value"].clone())
                .unwrap_or_else(|| match opt["type"].as_u64() {
                    Some(4) => json!(1),
                    Some(7 | 11) => json!("900"),
                    _ => json!("abc"),
                });
            args.push(json!({"name":opt["name"],"type":opt["type"],"value":sample}));
        }
        for mut node in path.into_iter().rev() {
            node["options"] = Value::Array(args);
            args = vec![node];
        }
        out.push(event(2, json!({"name":name,"options":args})));
    }
    let mut leaves = Vec::new();
    for schema in [global(false), control(false)] {
        for command in schema.as_array().unwrap() {
            visit(
                command["name"].as_str().unwrap(),
                &command["options"],
                Vec::new(),
                &mut leaves,
            );
        }
    }
    assert_eq!(leaves.len(), 51);
    for mut v in leaves {
        assert!(parse(&v, Some(11), Some(1)).is_ok(), "{v}");
        v["data"]["options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"user","type":3,"value":"9"}));
        assert!(parse(&v, Some(11), Some(1)).is_err());
    }
}

#[test]
fn actor_and_control_server_are_both_required_even_for_autocomplete() {
    let owner = event(
        2,
        json!({"name":"dsowner","options":[{"type":1,"name":"总览"}]}),
    );
    assert!(parse(&owner, Some(11), Some(2)).is_err());
    assert!(parse(&owner, Some(99), Some(1)).is_err());
    assert!(parse(&owner, Some(11), Some(1)).is_ok());
    assert!(parse(&private(owner), Some(11), None).is_err());
    let ac = event(
        4,
        json!({"name":"dsowner","options":[{"type":2,"name":"服务器组","options":[{
            "type":1,"name":"退出","options":[{"name":"服务器","type":3,"value":"甲","focused":true}]
        }]}]}),
    );
    assert_eq!(
        parse(&ac, Some(12), Some(1)).err().unwrap(),
        choices(Vec::new())
    );
    let parsed = parse(&ac, Some(11), Some(1)).unwrap();
    assert_eq!(parsed.path, "服务器组 退出");
    assert_eq!(parsed.focus.as_deref(), Some("服务器"));
    let mut admin = event(
        2,
        json!({"name":"dsadmin","options":[{"name":"清空记忆","type":1}]}),
    );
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
}

#[test]
fn component_permissions_and_context_are_rechecked_after_the_command() {
    for key in ["p8owner:confirm:7", "news:send:42"] {
        let press = event(3, json!({"custom_id":key}));
        assert!(parse(&press, Some(11), Some(1)).is_ok());
        assert!(parse(&press, Some(90), Some(1)).is_err());
        assert!(parse(&press, Some(11), Some(2)).is_err());
        assert!(parse(&private(press), Some(11), None).is_err());
    }
    let mut restricted = event(
        4,
        json!({"name":"dsadmin","options":[{
            "name":"长期记忆","type":2,"options":[{
                "name":"查看","type":1,"options":[{"name":"编号","type":4,"value":"","focused":true}]
            }]
        }]}),
    );
    assert!(parse(&restricted, None, None).is_ok());
    restricted["member"]["permissions"] = "0".into();
    assert_eq!(
        parse(&restricted, Some(11), Some(1)).err().unwrap(),
        choices(vec![])
    );
    let mut actor = dm("状态", json!([]));
    actor["channel"] = json!({"id":"10","guild_id":"2","type":0});
    assert!(parse(&actor, None, None).is_err());
    actor["channel"] = json!({"id":"12","guild_id":"1","type":0});
    assert!(parse(&actor, None, None).is_err());
    let mut group = private(actor);
    group["channel"] = json!({"id":"900","type":3});
    assert!(parse(&group, None, None).is_err());
}

#[test]
fn membership_and_stale_personal_prompt_forms_are_checked_before_writes() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    let select = |id: &str| dm("服务器", json!([{"name":"服务器","type":3,"value":id}]));
    app.run(&mut e, private(select("6")))?;
    assert!(app.db.dm_home(11)?.is_none());
    app.run(&mut e, private(select("1")))?;
    assert_eq!(app.db.dm_home(11)?, Some((1, Some(900))));
    app.db.set_dm_prompt(11, 1, "旧偏好")?;
    let form = app.run(&mut e, dm("个人提示词", json!([])))?;
    assert_eq!(form["type"], 9);
    assert_eq!(
        form["data"]["components"][0]["component"]["value"],
        "旧偏好"
    );
    let mut foreign = submission(&form, "错误写入");
    foreign["member"]["user"]["id"] = "12".into();
    app.run(&mut e, foreign)?;
    let mut incomplete = submission(&form, "");
    incomplete["data"]["components"] = json!([]);
    app.run(&mut e, incomplete)?;
    app.run(&mut e, submission(&form, &"长".repeat(1001)))?;
    assert_eq!(app.db.dm_prompt(11, 1)?, "旧偏好");
    app.run(&mut e, submission(&form, "  新偏好 "))?;
    assert_eq!(app.db.dm_prompt(11, 1)?, "新偏好");
    app.run(&mut e, select("2"))?;
    app.run(&mut e, submission(&form, "不应保存"))?;
    assert_eq!(app.db.dm_home(11)?, Some((2, Some(900))));
    assert_eq!(app.db.dm_prompt(11, 1)?, "新偏好");
    assert!(app.db.dm_prompt(11, 2)?.is_empty());
    Ok(())
}

#[test]
fn rp_edits_only_own_card_and_undo_works_in_dm() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    app.db.switch_dm(900, 11, 1)?;
    let rp = |op: &str| {
        event(
            2,
            json!({"name":"ds-rp","options":[{"type":3,"name":"操作","value":op}]}),
        )
    };
    let form = app.run(&mut e, rp("edit"))?;
    let mut stolen = submission(&form, "其他人");
    stolen["member"]["user"]["id"] = "17".into();
    app.run(&mut e, stolen)?;
    assert!(app.cards.get(1, 17)?.is_none());
    app.run(&mut e, submission(&form, "初稿"))?;
    app.run(&mut e, submission(&form, "第二版"))?;
    assert_eq!(app.cards.get(1, 11)?.unwrap().text, "第二版");
    app.run(&mut e, private(rp("undo")))?;
    assert_eq!(app.cards.get(1, 11)?.unwrap().text, "初稿");
    app.run(&mut e, rp("clear"))?;
    assert!(app.cards.get(1, 11)?.is_none());
    assert!(app.cards.restore_previous(1, 11, "甲", NOW)?.is_none());
    let pending = app.run(&mut e, rp("edit"))?;
    app.db.join_group(1, -1, NOW)?;
    app.db.join_group(2, -1, NOW)?;
    app.run(&mut e, submission(&pending, "旧服的人设"))?;
    assert!(app.cards.get(-1, 11)?.is_none());
    Ok(())
}

#[test]
fn dm_memory_search_pagination_and_sensitive_sharing_are_actor_specific() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    app.memory.dm_add(22, "其他人的私信", false, "user", NOW)?;
    for n in 0..30 {
        app.memory.dm_add(
            11,
            &format!("第 {n} 条。{}", "私".repeat(80)),
            true,
            "user",
            NOW,
        )?;
    }
    let mut autocomplete = dm(
        "记忆",
        json!([{"type":4,"name":"编号","value":"","focused":true}]),
    );
    autocomplete["type"] = 4.into();
    let options = app.run(&mut e, autocomplete)?;
    assert_eq!(options["data"]["choices"].as_array().unwrap().len(), 25);
    let listing = app.run(&mut e, dm("记忆", json!([])))?;
    let custom = &listing["data"]["components"][0]["components"][0]["custom_id"];
    let mut button = event(3, json!({"custom_id":custom}));
    let second = app.run(&mut e, button.clone())?;
    assert_eq!(second["type"], 7);
    assert!(!second.to_string().contains("其他人的私信"));
    button["member"]["user"]["id"] = "22".into();
    assert_eq!(app.run(&mut e, button)?["type"], 4);
    let action = |op: &str| {
        dm(
            "记忆",
            json!([{"type":3,"name":"操作","value":op},{"type":4,"name":"编号","value":1}]),
        )
    };
    app.run(&mut e, action("share"))?;
    assert!(app.memory.dm_get(11, 1)?.unwrap().shared_as.is_none());
    app.run(&mut e, action("public"))?;
    app.run(&mut e, action("share"))?;
    assert_eq!(
        app.memory.dm_get(11, 1)?.unwrap().shared_as.as_deref(),
        Some("甲")
    );
    app.run(&mut e, action("private"))?;
    assert!(app.memory.dm_get(11, 1)?.unwrap().shared_as.is_none());
    app.run(&mut e, action("delete"))?;
    assert!(app.memory.dm_get(11, 1)?.is_none());
    assert!(app.memory.dm_get(22, 1)?.is_some());
    Ok(())
}

#[test]
fn reminder_confirm_and_cancel_require_actor_and_source_channel() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    let rid = app.db.add_reminder(&Reminder {
        id: 0,
        owner_id: 11,
        owner_name: "甲".into(),
        guild_id: 1,
        channel_id: 10,
        dm: false,
        private: false,
        targets: vec![(11, "甲".into())],
        text: "回信".into(),
        say: None,
        due_at: NOW + 600.,
        created_at: NOW,
        status: "pending".into(),
    })?;
    let confirm = event(3, json!({"custom_id":button_id(true,rid)}));
    let mut wrong = confirm.clone();
    wrong["channel_id"] = "21".into();
    assert_eq!(app.run(&mut e, wrong)?["type"], 4);
    let mut other = confirm.clone();
    other["member"]["user"]["id"] = "12".into();
    assert_eq!(app.run(&mut e, other)?["type"], 4);
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "pending");
    let result = app.run(&mut e, confirm)?;
    assert_eq!(result["type"], 7);
    assert_eq!(result["data"]["components"], json!([]));
    let cancel = event(
        2,
        json!({"name":"ds-dm","options":[{"type":2,"name":"提醒","options":[{
            "type":1,"name":"取消","options":[{"name":"编号","type":4,"value":rid}]
        }]}]}),
    );
    let mut stranger = cancel.clone();
    stranger["member"]["user"]["id"] = "12".into();
    app.run(&mut e, stranger)?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "set");
    let done = app.run(&mut e, private(cancel))?;
    assert_eq!(app.db.reminder(rid)?.unwrap().status, "cancelled");
    // 取消的是哪一条写出来，选错了看得出。
    let text = done["data"]["content"].as_str().unwrap();
    assert!(text.starts_with("已取消："), "{text}");
    assert!(text.ends_with(" · <#10> · 提醒你，回信"), "{text}");
    Ok(())
}

#[test]
fn personal_reminder_ids_survive_a_change_in_due_order() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    let add = |after, text: &str| {
        app.db.add_reminder(&Reminder {
            id: 0,
            owner_id: 11,
            owner_name: "甲".into(),
            guild_id: 1,
            channel_id: 900,
            dm: true,
            private: true,
            targets: vec![(11, "甲".into())],
            text: text.into(),
            say: None,
            due_at: NOW + after,
            created_at: NOW,
            status: "set".into(),
        })
    };
    let command = |kind, action: &str, options: Value| {
        private(event(
            kind,
            json!({"name":"ds-dm","options":[{"type":2,"name":"提醒","options":[
                {"type":1,"name":action,"options":options}
            ]}]}),
        ))
    };
    let later = add(600., "晚一点")?;
    let early = add(300., "早一点")?;
    let list = app.run(&mut e, command(2, "查看", json!([])))?;
    let top = list["data"]["content"]
        .as_str()
        .unwrap()
        .lines()
        .nth(1)
        .unwrap();
    assert!(
        top.starts_with(&format!("({early}) ")) && top.contains("早一点"),
        "{top}"
    );

    // 查看后又多了一条更早的提醒，自动补全和手输的旧编号仍须指向同一条。
    let newest = add(120., "临时插入")?;
    let choices = app.run(
        &mut e,
        command(
            4,
            "取消",
            json!([
                {"name":"编号","type":4,"value":"","focused":true}
            ]),
        ),
    )?;
    for (index, id) in [newest, early, later].into_iter().enumerate() {
        let choice = &choices["data"]["choices"][index];
        assert_eq!(choice["value"], id);
        assert!(
            choice["name"]
                .as_str()
                .unwrap()
                .starts_with(&format!("({id}) "))
        );
    }
    let done = app.run(
        &mut e,
        command(
            2,
            "取消",
            json!([
                {"name":"编号","type":4,"value":early}
            ]),
        ),
    )?;
    assert!(done["data"]["content"].as_str().unwrap().contains(top));
    assert_eq!(app.db.reminder(early)?.unwrap().status, "cancelled");
    for other in [newest, later] {
        assert_eq!(app.db.reminder(other)?.unwrap().status, "set");
    }
    Ok(())
}

#[test]
fn dm_preference_commands_leave_the_same_users_other_guild_reply_in_flight() -> Test {
    for preference in ["个人提示词", "low", "off"] {
        let app = App::new()?;
        let mut e = app.engine()?;
        app.db.switch_dm(900, 11, 1)?;
        let reach = |level: &str| dm("主动", json!([{"name":"档位","type":3,"value":level}]));
        if preference == "off" {
            app.run(&mut e, reach("low"))?;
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
        assert!(e.handle_message(message(true), NOW - 5.)?);
        assert!(e.handle_message(message(false), NOW - 5.)?);
        let info = ChannelInfo {
            bot_name: "小D".into(),
            dm_user: Some(11),
            dm_with: Some("甲".into()),
            ..Default::default()
        };
        let Step::Request(direct) = e.start(900, &info, NOW)? else {
            panic!("预期私信请求")
        };
        let Step::Request(public) = e.start(200, &ChannelInfo::default(), NOW)? else {
            panic!("预期乙服请求")
        };
        if preference == "个人提示词" {
            let form = app.run(&mut e, dm("个人提示词", json!([])))?;
            app.run(&mut e, submission(&form, "偏好简短回复"))?;
            assert_eq!(app.db.dm_prompt(11, 1)?, "偏好简短回复");
        } else {
            app.run(&mut e, reach(preference))?;
            assert_eq!(app.db.dm_reach(11)?.is_some(), preference != "off");
        }
        let answer = Completion {
            content: json!({"actions":[{"type":"reply","messages":["收到啦"]}]}).to_string(),
            ..Default::default()
        };
        assert!(matches!(
            e.finish(direct, Ok(answer.clone()), NOW + 1.)?,
            Step::Idle
        ));
        let Step::Send(mut out) = e.finish(public, Ok(answer), NOW + 1.)? else {
            panic!("修改私信偏好 {preference} 中断了乙服的回复")
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::Text { text, .. }) if text == "收到啦"
        ));
        e.acknowledge(&mut out, true)?;
        assert_eq!(app.db.record_turns(200)?.len(), 2);
        assert!(app.db.record_turns(900)?.is_empty());
    }
    Ok(())
}

#[test]
fn preference_updates_and_history_clear_preserve_independent_data() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    app.db.switch_dm(900, 11, 1)?;
    app.db.set_dm_prompt(11, 1, "不在状态中展示的原文")?;
    app.memory.dm_add(11, "保密", true, "user", NOW)?;
    let times = dm(
        "主动",
        json!([{"name":"档位","type":3,"value":"low"},{"name":"从几点","type":4,"value":22},
        {"name":"到几点","type":4,"value":2}]),
    );
    app.run(&mut e, times)?;
    let reach = app.db.dm_reach(11)?.unwrap();
    assert_eq!((reach.from_hour, reach.until_hour), (Some(22), Some(2)));
    app.run(
        &mut e,
        dm("更新公告", json!([{"name":"值","type":3,"value":"off"}])),
    )?;
    assert!(app.db.announce_off(11)?);
    app.run(&mut e, private(dm("清空", json!([]))))?;
    assert!(app.memory.dm_get(11, 1)?.is_some());
    assert!(!app.db.dm_prompt(11, 1)?.is_empty());
    let state = app.run(&mut e, dm("状态", json!([])))?;
    assert!(!state.to_string().contains("不在状态中展示的原文"));
    app.run(
        &mut e,
        dm("主动", json!([{"name":"档位","type":3,"value":"off"}])),
    )?;
    assert!(app.db.dm_reach(11)?.is_none());
    Ok(())
}

#[test]
fn no_ping_and_safe_fallback_for_unavailable_music() -> Test {
    let app = App::new()?;
    let mut e = app.engine()?;
    let music = event(
        2,
        json!({"name":"ds-music","options":[{"name":"暂停","type":1}]}),
    );
    let body = app.run(&mut e, music)?;
    assert!(body.to_string().contains("点歌没有启用"));
    let text = reply(format!("@everyone <@123> {}", "🙂".repeat(3000)));
    assert_eq!(
        text["data"]["content"].as_str().unwrap().chars().count(),
        2000
    );
    assert_eq!(text["data"]["allowed_mentions"]["parse"], json!([]));
    Ok(())
}

#[test]
fn private_commands_say_why_nothing_can_be_sent_and_what_happens_next() -> Test {
    let text = |v: &Value| v["data"]["content"].as_str().unwrap().to_owned();
    let mut app = App::new()?;
    let look = || dm("主动", json!([]));
    {
        let mut e = app.engine()?;
        let low = dm("主动", json!([{"name":"档位","type":3,"value":"low"}]));
        let out = text(&app.run(&mut e, low)?);
        assert!(
            out.starts_with("主动私信：低 · 你 6～10 小时没找它，它会来找你说句话，一天最多 1～2 次 · 时段：全天 · 连着 3 次你都没回就先停下，等你说话了再继续\n⚠️ 你还没私信过它：先私信它说句话，它才知道往哪发。\n"),
            "{out}"
        );
        app.db.switch_dm(900, 11, 1)?;
        assert!(!text(&app.run(&mut e, look())?).contains("⚠️"));
        let night =
            json!([{"name":"从几点","type":4,"value":22},{"name":"到几点","type":4,"value":2}]);
        let out = text(&app.run(&mut e, dm("主动", night))?);
        assert!(out.contains("时段：22 点到第二天 2 点"), "{out}");
        e.settings.set(Scope::Guild(1), "dm", &json!("关")).unwrap();
        assert!(text(&app.run(&mut e, look())?).ends_with(
            "⚠️ 你的私信现在用的那个服务器关掉了私信，它发不了：用 `/ds-dm 服务器` 换一个。"
        ));
        let here = text(&app.run(&mut e, dm("服务器", json!([])))?);
        assert!(
            here.starts_with("这个服务器关掉了私信（管理员可以用"),
            "{here}"
        );
    }
    // 原来那个服务器不在可用的里面：说清楚为什么，下次会改用哪个。
    app.guilds = vec![(2, "乙服".into())];
    let next = "下次私信时会改用「乙服」，私信记录会清空（也可以用 `/ds-dm 服务器` 自己选）。";
    let mut e = app.engine()?;
    let state = || dm("状态", json!([]));
    assert_eq!(
        text(&app.run(&mut e, state())?),
        format!("⚠️ 它已经不在私信原来用的那个服务器里了。{next}")
    );
    let place = ChannelPlace {
        guild_id: 1,
        name: "大厅".into(),
        public: true,
        ..Default::default()
    };
    e.set_place(10, place, "甲服")?;
    assert_eq!(
        text(&app.run(&mut e, state())?),
        format!("⚠️ 私信原来用的「甲服」现在关掉了私信。{next}")
    );
    e.settings.unset(Scope::Guild(1), "dm").unwrap();
    assert_eq!(
        text(&app.run(&mut e, state())?),
        format!("⚠️ 你已经不在私信原来用的「甲服」里了。{next}")
    );
    drop(e);
    app.guilds.clear();
    let mut e = app.engine()?;
    assert!(
        text(&app.run(&mut e, state())?)
            .ends_with("现在没有别的你和它都在、开着私信的服务器，私信暂时聊不了。")
    );
    Ok(())
}

/// 填到一半时，别的选项可能还没选好，或者填的是列表里显示的名字。照样给出候选。
#[test]
fn suggestions_accept_a_half_filled_form() {
    let ask = |options: Value| {
        event(
            4,
            json!({"name":"dsadmin","options":[{"name":"设置","type":1,"options":options}]}),
        )
    };
    let value = json!({"name":"值","type":3,"value":"","focused":true});
    let shown = global(false).to_string();
    assert!(shown.contains("主动发言"));
    for (key, known) in [("主动发言", true), ("proactive", true), ("主动", false)] {
        let form = ask(json!([{"name":"参数","type":3,"value":key}, value]));
        let i = parse(&form, Some(11), Some(1)).unwrap_or_else(|e| panic!("{key}：{e}"));
        let kept = i.options["参数"].as_str().unwrap_or_default();
        assert!(
            if known {
                matches!(kept, "proactive" | "主动发言")
            } else {
                matches!(kept, "" | "主动")
            },
            "{key} → {kept}"
        );
    }
    // 真的提交时照旧逐项核对。
    let mut sent = ask(json!([{"name":"参数","type":3,"value":"主动"},
        {"name":"值","type":3,"value":"开"}]));
    sent["type"] = 2.into();
    let strict = parse(&sent, Some(11), Some(1));
    let loose = global(false)
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "dsadmin")
        .and_then(|c| {
            c["options"]
                .as_array()?
                .iter()
                .find(|o| o["name"] == "设置")
        })
        .is_some_and(|o| o["options"][0]["choices"].is_null());
    assert_eq!(strict.is_ok(), loose);
}
