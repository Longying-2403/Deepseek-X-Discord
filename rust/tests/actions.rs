use dsbot::actions::{
    Action, MusicOp, ReminderOp, Removal, complete_response, dump_actions, mentions_kinds,
    parse_actions, parse_response, reply_messages, salvage_response,
};
use dsbot::memory::{MemoryOp, coerce_flag, coerce_no, parse_memory_op};
use serde_json::json;
use std::borrow::Cow;

mod reference;

#[test]
fn parse_failure_and_deliberate_silence_are_different() {
    for invalid in ["", "嗯", "{}", "null", r#"{"actions":5}"#] {
        let (actions, stored) = parse_response(invalid);
        assert!(actions.is_empty() && stored.is_none());
        assert!(!parse_actions(invalid).1);
    }
    for raw in [
        "[]",
        r#"{"action":"pass"}"#,
        r#"{"actions":null}"#,
        r#"{"actions":"none"}"#,
    ] {
        let (actions, stored) = parse_response(raw);
        assert!(actions.is_empty() && matches!(stored, Some(Cow::Borrowed(s)) if s == raw));
        assert!(parse_actions(raw).1);
    }
}

#[test]
fn repair_keeps_only_finished_reply_text_and_never_revives_other_actions() {
    let raw = r#"[{"type":"desktop","op":"open","app":"画板"},{"type":"memory","add":"周五"},
        {"type":"react","emoji":"👍"},{"type":"reply","to":2,"messages":["好","还没写完"#;
    let (actions, stored) = salvage_response(raw).unwrap();
    assert!(
        matches!(&actions[..], [Action::Reply { messages, target }] if messages == &["好"] && target.to == Some(2))
    );
    assert_eq!(parse_actions(&stored).0, actions);
    assert!(!stored.contains("画板") && !stored.contains("周五"));

    let item = r#"{"type":"persona","text":"局部人设","scope":"channel"}"#;
    for raw in [
        format!("[{item}"),
        format!("```json\n{item}"),
        format!("说明 {item}"),
    ] {
        assert!(parse_actions(&raw).1, "未截断时仍应兼容宽松格式");
        assert!(!complete_response(&raw));
        assert!(salvage_response(&raw).unwrap().0.is_empty());
    }
    for raw in [format!("[{item}]"), format!("```JSON\n{item}\n```")] {
        assert!(complete_response(&raw));
        assert!(matches!(
            salvage_response(&raw).unwrap().0[..],
            [Action::Persona { .. }]
        ));
    }
}

#[test]
fn only_send_actions_use_up_the_five_slots() {
    let body = "甲".repeat(2000) + "🐟";
    let raw = json!({"actions":[
        {"type":"react","to":"#1","emoji":"👍"},
        {"type":"sticker","name":"星星","to":1,"quote":true},
        {"type":"meme","name":"橘猫"},
        {"type":"image","image":"第2张"},
        {"type":"reply","messages":[body,"多一句"]},
        {"type":"reply","messages":["再多一句"]},
        {"type":"memory","add":"周五拍照"},
        {"type":"dm_memory","edit":"第3条","sensitive":false}
    ]})
    .to_string();
    let (actions, stored) = parse_response(&raw);
    assert_eq!(
        actions.iter().map(Action::kind).collect::<Vec<_>>(),
        [
            "react",
            "sticker",
            "meme",
            "pick",
            "reply",
            "memory",
            "dm_memory"
        ]
    );
    assert!(
        matches!(&actions[4], Action::Reply { messages, .. } if messages.len() == 2 && messages.concat() == body + "\n多一句\n再多一句")
    );
    assert_eq!(stored.as_deref(), Some(dump_actions(&actions).as_str()));
    assert!(parse_actions(&stored.unwrap()).0 == actions);
    assert_eq!(reply_messages(&"很长".repeat(6000)).len(), 5);
    assert_eq!(reply_messages("好 :cat:〔跳舞的猫〕"), ["好 :cat:"]);
}

/// 每个回复动作：回哪一条，分成哪几条发。
fn replies(actions: &[Action]) -> Vec<(Option<i32>, Vec<&str>)> {
    let reply = |a| match a {
        &Action::Reply {
            target,
            ref messages,
        } => Some((target.to, messages.iter().map(String::as_str).collect())),
        _ => None,
    };
    actions.iter().filter_map(reply).collect()
}

#[test]
fn a_long_list_ends_up_in_the_fifth_message_instead_of_losing_its_end() {
    let dishes = ["豆腐", "青菜", "鱼", "汤", "饭", "面", "饺子", "茶"];
    let menu =
        |n: usize| json!({"actions":[{"type":"reply","to":3,"messages":dishes[..n]}]}).to_string();
    // 五条以内连 JSON 都不改写，前文的缓存才接得上。
    let five = menu(5);
    let (actions, stored) = parse_response(&five);
    assert_eq!(replies(&actions), [(Some(3), dishes[..5].to_vec())]);
    assert!(matches!(stored, Some(Cow::Borrowed(s)) if s == five));

    // 空的一段不发，整条都空就当没说。
    let raw = r#"[{"type":"reply","messages":[" ","\n"]},{"type":"reply","messages":["在",""]}]"#;
    assert_eq!(replies(&parse_actions(raw).0), [(None, vec!["在"])]);

    let eight = menu(8);
    let (actions, stored) = parse_response(&eight);
    let expected = vec!["豆腐", "青菜", "鱼", "汤", "饭\n面\n饺子\n茶"];
    assert_eq!(replies(&actions), [(Some(3), expected)]);
    // 记下来的就是发出去的。
    assert_eq!(parse_actions(&stored.unwrap()).0, actions);
}

#[test]
fn a_long_reply_leaves_room_for_the_next_person_and_the_picture() {
    let raw = json!({"actions":[
        {"type":"reply","to":1,"messages":["一","二","三","四","五"]},
        {"type":"pick","to":1,"image":2},
        {"type":"reply","to":2,"messages":["甲","乙"]},
        {"type":"sticker","name":"星星"},
        {"type":"memory","add":"周五拍照"}
    ]})
    .to_string();
    let (actions, _) = parse_response(&raw);
    assert_eq!(
        replies(&actions),
        [
            (Some(1), vec!["一", "二\n三\n四\n五"]),
            (Some(2), vec!["甲\n乙"])
        ]
    );
    let kinds: Vec<_> = actions.iter().map(Action::kind).collect();
    assert_eq!(kinds, ["reply", "pick", "reply", "sticker", "memory"]);
}

#[test]
fn one_reply_split_over_many_actions_is_put_back_together() {
    let mut items: Vec<_> = (1..=10)
        .map(|i| json!({"type":"reply","to":7,"messages":[format!("第{i}样")]}))
        .collect();
    // 第八项以后只收文字，别的动作照旧不办。
    items.push(json!({"type":"search","query":"菜价"}));
    items.insert(0, json!({"type":"sticker","name":"星星"}));
    let (actions, _) = parse_response(&json!({"actions": items}).to_string());
    assert_eq!(
        replies(&actions),
        [(
            Some(7),
            vec![
                "第1样",
                "第2样",
                "第3样",
                "第4样\n第5样\n第6样\n第7样\n第8样\n第9样\n第10样"
            ]
        )]
    );
    let kinds: Vec<_> = actions.iter().map(Action::kind).collect();
    assert_eq!(kinds, ["sticker", "reply"]);
}

#[test]
fn answers_to_five_people_come_before_a_sticker_and_a_sixth_does_not_fit() {
    let answer = |to: i32| json!({"type":"reply","to":to,"messages":[format!("答{to}")]});
    let raw = |people: i32| {
        let mut items = vec![json!({"type":"sticker","name":"星星"})];
        items.extend((1..=people).map(answer));
        json!({"actions": items}).to_string()
    };
    // 图是找来给人看的，排在前面就先发，排在最后又放不下才不发。
    let mut items: Vec<_> = (1..=5).map(answer).collect();
    items.push(json!({"type":"pick","image":1}));
    let picture_last = json!({"actions": items}).to_string();
    let (actions, stored) = parse_response(&picture_last);
    assert_eq!((replies(&actions).len(), actions.len()), (5, 5));
    assert_eq!(stored.unwrap(), dump_actions(&actions));
    for people in [5, 6] {
        let raw = raw(people);
        let (actions, stored) = parse_response(&raw);
        let to: Vec<_> = replies(&actions).into_iter().map(|(to, _)| to).collect();
        assert_eq!(to, (1..=5).map(Some).collect::<Vec<_>>());
        assert_eq!(actions.len(), 5);
        assert_eq!(stored.unwrap(), dump_actions(&actions));
    }
}

#[test]
fn a_joined_code_block_stays_closed_in_every_message() {
    let line = "let x = 1; // 一行代码\n".repeat(150);
    let code = format!("```rust\n{line}```");
    let raw = json!({"actions":[
        {"type":"reply","messages":["一","二","三","四",code,"完"]}
    ]})
    .to_string();
    let (actions, _) = parse_response(&raw);
    let sent = replies(&actions).remove(0).1;
    assert_eq!(sent[..2], ["一", "二"]);
    assert_eq!(sent.len(), 5);
    assert!(sent.iter().all(|s| s.matches("```").count() % 2 == 0));
    assert_eq!(sent.concat().matches("一行代码").count(), 150);
    assert!(sent[4].ends_with("```\n完"));
}

#[test]
fn text_that_fits_into_five_messages_is_never_cut() {
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    let sentence = "今天的风很大，窗户一直在响。";
    // 每段的字数。总数都在一万字以内，按整行切却放不下。
    let cases: [&[usize]; 6] = [
        &[2200, 2200, 2200],
        &[2100, 2100, 2100, 2100],
        &[1500; 6],
        &[1001; 6],
        &[300; 30],
        &[9900],
    ];
    // 一段话超过两千字，也断在句子结尾。
    let long = sentence.repeat(150);
    let raw = json!({"actions":[{"type":"reply","messages":[long,"完"]}]}).to_string();
    let (actions, _) = parse_response(&raw);
    for (sent, count) in [
        (replies(&actions).remove(0).1, 3),
        (
            reply_messages(&long).iter().map(String::as_str).collect(),
            2,
        ),
    ] {
        assert_eq!(sent.len(), count);
        assert!(sent[0].ends_with("一直在响。") && sent[1].starts_with("今天的风"));
    }
    for sizes in cases {
        let texts: Vec<String> = sizes
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                format!("{i}{}", sentence.repeat(n))
                    .chars()
                    .take(n)
                    .collect()
            })
            .collect();
        let raw = json!({"actions":[{"type":"reply","messages":texts}]}).to_string();
        let (actions, _) = parse_response(&raw);
        let sent = replies(&actions).remove(0).1;
        assert!(sent.len() <= 5, "{sizes:?} 变成了 {} 条", sent.len());
        assert!(sent.iter().all(|s| s.chars().count() <= 2000), "{sizes:?}");
        assert_eq!(squash(&sent.concat()), squash(&texts.concat()), "{sizes:?}");
    }
}

#[test]
fn preserve_original_json_and_distinguish_targets() {
    let raw = "```Json\n[{\"type\": \"say\", \"to\": \"##3\", \"message\":\"你好\", \"quote\":true}]\n```";
    let (actions, stored) = parse_response(raw);
    assert!(matches!(stored, Some(Cow::Borrowed(s)) if s == raw));
    assert_eq!(
        dump_actions(&actions),
        r#"{"actions": [{"type": "reply", "to": 3, "quote": true, "messages": ["你好"]}]}"#
    );
    let raw = r##"[{"type":"read","to":true},{"type":"card","to":2147483648,"text":"a"},{"type":"read","to":"#5"}]"##;
    assert!(matches!(parse_actions(raw).0[..], [Action::Read { to: 5 }]));
}

#[test]
fn memory_flags_distinguish_missing_from_false() {
    assert_eq!(coerce_no(&json!("（7）")), Some(7));
    for invalid in [
        json!(true),
        json!("⑦"),
        json!("1234567890"),
        json!(-2147483648_i64),
    ] {
        assert_eq!(coerce_no(&invalid), None);
    }
    assert_eq!(coerce_flag(&json!("不敏感")), Some(false));
    assert_eq!(coerce_flag(&json!("不确定")), None);
    assert!(matches!(
        parse_memory_op(&json!({"op":"edit","no":"第3条","private":"否"})),
        Some(MemoryOp::Edit {
            no: 3,
            text: None,
            sensitive: Some(false)
        })
    ));
    assert!(parse_memory_op(&json!({"edit":3})).is_none());
    assert!(parse_memory_op(&json!({"edit":3,"text":"","private":true})).is_none());
}

#[test]
fn debug_output_omits_private_content() {
    let raw = r#"[{"type":"dm_memory","add":"保密"},{"type":"card","to":3,"text":"保密"}]"#;
    let (actions, _) = parse_actions(raw);
    assert_eq!(actions.len(), 2);
    assert!(!format!("{actions:?}").contains("保密"));
}

#[test]
fn privacy_scrub_recognizes_aliases_even_after_the_limit() {
    let raw = r#"[0,0,0,0,0,0,0,0,{"type":" UPDATE_CARD "},{"type":"look_back"}]"#;
    assert!(parse_actions(raw).0.is_empty());
    assert!(mentions_kinds(raw, &["card"]));
    assert!(mentions_kinds(raw, &["recall"]));
    assert!(!mentions_kinds(raw, &["who"]));
    assert!(mentions_kinds(
        r#"{"type":"查人设卡","name":"未闭合"#,
        &["who"]
    ));
}

#[test]
fn music_removals_deduplicate_and_keep_the_order() {
    let raw = r#"[{"type":"music","op":"remove","index":["甲",3,3,"第2首","甲"]},
                  {"type":"music","op":"remove","index":1,"query":"乙"}]"#;
    let (actions, _) = parse_actions(raw);
    let removals: Vec<_> = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::Music {
                op: MusicOp::Remove(selection),
                ..
            } => Some(selection),
            _ => None,
        })
        .collect();
    assert_eq!(
        removals,
        [
            Removal::Index(3),
            Removal::Query("甲".into()),
            Removal::Query("第2首".into()),
            Removal::Query("乙".into())
        ]
    );
}

#[test]
fn reminder_prefers_relative_time_and_deduplicates_names() {
    let raw = r#"{"type":"提醒","minutes":"15","at":"20:00","text":"喝 水","who":["@甲","＠甲","乙"],"dm":"是"}"#;
    let (actions, _) = parse_actions(raw);
    assert!(matches!(&actions[..],
        [Action::Remind {op:ReminderOp::Add {minutes: Some(15.0), at:None, who, dm:true, ..}, ..}] if who == &["甲","乙"]));
}

#[test]
fn parsing_matches_the_reference() {
    let data = reference::load("actions");
    let kinds = |actions: &[Action]| actions.iter().map(Action::kind).collect::<Vec<_>>();
    let parsed = reference::recompute(&data["parsed"], |row| {
        let raw = row["raw"].as_str().unwrap();
        let (actions, stored) = parse_response(raw);
        assert_eq!(parse_actions(raw).1, stored.is_some(), "{raw}");
        let desktop: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Desktop { to, op, target } => Some(json!([to, op, target])),
                _ => None,
            })
            .collect();
        let mentions = ["card", "who", "recall", "memory"].map(|k| mentions_kinds(raw, &[k]));
        json!({
            "raw": raw,
            "kinds": kinds(&actions),
            "stored": stored,
            "dump": dump_actions(&actions),
            "mentions": mentions,
            "desktop": desktop,
        })
    });
    // 一份完整的回答在每个位置断开，看还能救回什么
    let cut = reference::recompute(&data["cut"], |row| {
        let raw = row["raw"].as_str().unwrap();
        let (actions, stored) = salvage_response(raw).unzip();
        json!({
            "raw": raw,
            "complete": complete_response(raw),
            "stored": stored,
            "kinds": kinds(&actions.unwrap_or_default()),
        })
    });
    reference::settle("actions", json!({"parsed": parsed, "cut": cut}));
}
