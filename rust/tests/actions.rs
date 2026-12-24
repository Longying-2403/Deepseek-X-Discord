use dsbot::actions::{
    Action, MusicOp, ReminderOp, Removal, complete_response, dump_actions, mentions_kinds,
    parse_actions, parse_response, reply_messages, salvage_response,
};
use dsbot::memory::{MemoryOp, coerce_flag, coerce_no, parse_memory_op};
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;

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
        {"type":"reply","messages":[body,"超额"]},
        {"type":"reply","messages":["也超额"]},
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
        matches!(&actions[4], Action::Reply { messages, .. } if messages.len() == 2 && messages.concat() == body)
    );
    assert_eq!(stored.as_deref(), Some(dump_actions(&actions).as_str()));
    assert!(parse_actions(&stored.unwrap()).0 == actions);
    assert_eq!(reply_messages(["很长".repeat(6000).as_str()]).len(), 5);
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

#[derive(Deserialize)]
struct Case {
    raw: String,
    kinds: Vec<String>,
    stored: Option<String>,
    dump: String,
    mentions: [bool; 4],
    desktop: Vec<Value>,
}

#[derive(Deserialize)]
struct Cut {
    raw: String,
    complete: bool,
    stored: Option<String>,
    kinds: Vec<String>,
}

#[derive(Deserialize)]
struct Reference {
    parsed: Vec<Case>,
    cut: Vec<Cut>,
}

#[test]
fn python_reference() {
    let Some(path) = std::env::var_os("DSBOT_ACTIONS_CASES") else {
        return;
    };
    let all: Reference = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases = all.parsed;
    assert!(!cases.is_empty() && all.cut.len() > 500);
    for (i, case) in all.cut.iter().enumerate() {
        assert_eq!(complete_response(&case.raw), case.complete, "完整性 {i}");
        let (actions, stored) = salvage_response(&case.raw).unzip();
        assert_eq!(stored, case.stored, "截断 {i}：{}", case.raw);
        let kinds: Vec<_> = actions.iter().flatten().map(Action::kind).collect();
        assert_eq!(kinds, case.kinds, "截断后的动作 {i}");
    }
    for (i, case) in cases.iter().enumerate() {
        let (actions, stored) = parse_response(&case.raw);
        assert_eq!(
            parse_actions(&case.raw).1,
            case.stored.is_some(),
            "解析结果 {i}"
        );
        assert_eq!(
            actions.iter().map(Action::kind).collect::<Vec<_>>(),
            case.kinds,
            "动作 {i}"
        );
        assert_eq!(stored.as_deref(), case.stored.as_deref(), "历史 {i}");
        assert_eq!(dump_actions(&actions), case.dump, "规范 JSON {i}");
        let mentions = ["card", "who", "recall", "memory"].map(|k| mentions_kinds(&case.raw, &[k]));
        assert_eq!(mentions, case.mentions, "隐私清理 {i}");
        let desktop: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Desktop { to, op, target } => Some(json!([to, op, target])),
                _ => None,
            })
            .collect();
        assert_eq!(desktop, case.desktop, "桌面操作 {i}");
    }
    println!(
        "{} 组动作与历史、{} 个截断位置逐项一致",
        cases.len(),
        all.cut.len()
    );
}
