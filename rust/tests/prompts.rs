use dsbot::prompts::*;
use serde_json::json;

mod reference;

#[test]
fn substitution_does_not_reinterpret_replacement_text() {
    let result = format_prompt(
        "{{\"example\": \"{name}\"}} {other} {name}",
        &[("name", "{other}"), ("other", "A")],
    );
    assert_eq!(result, r#"{"example": "{other}"} A {other}"#);
    assert_eq!(clean_persona("\u{1c}<人设>  普通  </人设>\t"), "普通");
}

#[test]
fn private_preferences_and_memories_only_appear_in_dms() {
    let mut ctx = SystemPrompt {
        guild: "服务器".into(),
        name: "小鲸".into(),
        persona: "<人设>沿用群聊人设</人设>".into(),
        dm_prompt: "私下称呼\r\n\r\n{user}\n".into(),
        dm_memories: Some(vec![(7, "测试记忆".into(), true)]),
        ..Default::default()
    };
    let public = build_system_prompt(&ctx);
    assert!(public.starts_with(SYSTEM_RULES));
    assert!(!public.contains("私下称呼"));
    assert!(!public.contains("测试记忆"));
    ctx.dm_with = Some("甲".into());
    let private = build_system_prompt(&ctx);
    assert!(private.contains("<人设>\n沿用群聊人设\n</人设>"));
    assert!(private.contains("> 私下称呼\n> \n> {user}\n偏好"));
    assert!(private.contains("(7) 测试记忆〔敏感〕"));
    assert!(private.contains(r#"{"type":"reply","messages":["九点"]}"#));
}

#[test]
fn other_server_counts_do_not_invalidate_the_prefix() {
    let mut ctx = SystemPrompt {
        links: "off".into(),
        auto_links: true,
        cards: Some(vec![]),
        cards_elsewhere: 1,
        sync: Some(vec![]),
        sync_foreign: true,
        sync_cards: false,
        ..Default::default()
    };
    let first = build_system_prompt(&ctx);
    assert!(first.ends_with(&format!("{SYNC_FOREIGN_CARDS}\n")));
    assert!(!first[SYSTEM_RULES.len()..].contains("（没人叫你时也能打开）"));
    ctx.cards_elsewhere = 42;
    assert!(build_system_prompt(&ctx) == first);
    ctx.links = "x".into();
    assert!(build_system_prompt(&ctx)[SYSTEM_RULES.len()..].contains("（没人叫你时也能打开）"));
}

#[test]
fn review_schema_only_lists_enabled_actions() {
    let review = build_review_prompt(&ReviewPrompt {
        dm: true,
        cards: true,
        dm_memory: true,
        ..Default::default()
    });
    assert!(review.contains(REVIEW_CARDS_SENSITIVE_DM));
    assert!(review.contains(r#"{"cards": [], "dm_memory": []}"#));
}

#[test]
fn prompts_match_the_reference() {
    let data = reference::load("prompts");
    let systems = reference::recompute(&data["systems"], |row| {
        let input: SystemPrompt = serde_json::from_value(row[0].clone()).unwrap();
        json!([row[0], build_system_prompt(&input)])
    });
    let reviews = reference::recompute(&data["reviews"], |row| {
        let input: ReviewPrompt = serde_json::from_value(row[0].clone()).unwrap();
        json!([row[0], build_review_prompt(&input)])
    });
    let auxiliary = reference::recompute(&data["auxiliary"], |row| {
        let template = match row[0].as_str().unwrap() {
            "SUMMARY_SYSTEM" => SUMMARY_SYSTEM,
            "BUBBLE_TOPICS_SYSTEM" => BUBBLE_TOPICS_SYSTEM,
            "REMIND_CONFIRM" => REMIND_CONFIRM,
            "GALLERY_HEAD" => GALLERY_HEAD,
            "MUSIC_NOW_AT" => MUSIC_NOW_AT,
            name => panic!("未登记的参考模板 {name}"),
        };
        let fields: Vec<_> = row[1]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str().unwrap()))
            .collect();
        json!([row[0], row[1], format_prompt(template, &fields)])
    });
    reference::settle(
        "prompts",
        json!({"systems": systems, "reviews": reviews, "auxiliary": auxiliary}),
    );
}
