use dsbot::{
    models::{ChatMessage, Role},
    prompts::{CARDS_HEAD, MUSIC_IDLE},
    render::*,
};
use serde_json::json;

mod reference;

#[test]
fn withdrawal_only_changes_the_matching_text_block() {
    let memory = render_dm_memory("阿明", &["个人偏好".into()]).join("\n");
    let other = render_dm_memory("阿明2", &["同名用户".into()]).join("\n");
    let file = format!("【#7 的文件「例子」】\n<<<\n{memory}\n>>>");
    let input = json!([
        {"type":"text","text": format!("{memory}\n{other}"), "extra":"保留"},
        {"type":"image_url","image_url":{"url":"data:test","detail":"low"}},
        {"type":"text","text":file}
    ]);
    let cleaned = drop_dm_memory(&input, "阿明");
    assert_eq!(
        cleaned[0],
        json!({"type":"text","text":other,"extra":"保留"})
    );
    assert_eq!(cleaned[1], input[1]);
    assert_eq!(cleaned[2], input[2]);
    assert_eq!(drop_dm_memory(&cleaned, "阿明"), cleaned);
    assert_eq!(public_lines(&input), [memory]);
}

#[test]
fn crossing_guilds_removes_private_context_but_preserves_original_messages() {
    let cards = format!("{CARDS_HEAD}\n<<<\n【甲】\n卡片正文\n>>>");
    let content = json!(format!(
        "{cards}\n（你翻了 #私密 的记录：）\n<<<\n记录\n>>>\n#1 甲：我的发言"
    ));
    let scrubbed = drop_local(&content, false);
    assert_eq!(scrubbed, "#1 甲：我的发言");
    assert_eq!(drop_local(&scrubbed, false), scrubbed);
    assert_eq!(card_texts(&drop_local(&content, true)), ["卡片正文"]);
    assert_eq!(review_text(&content), ["#1 甲：我的发言"]);
    assert_eq!(public_lines(&content), ["#1 甲：我的发言"]);
}

#[test]
fn restore_channel_and_voice_state_without_trusting_file_bodies() {
    let playing = "（现在语音频道正在放歌。）";
    let mut turns = vec![ChatMessage::new(
        Role::User,
        format!("{playing}\n<<<\n{MUSIC_IDLE}\n>>>"),
    )];
    assert_eq!(last_music_line(&turns).as_deref(), Some(playing));
    assert_eq!(last_listed(&turns), None);
    turns.push(ChatMessage::new(
        Role::User,
        render_channel_list(&["#闲聊".into()], 2).join("\n"),
    ));
    assert_eq!(last_listed(&turns), Some(vec!["#闲聊".into()]));
    turns.push(ChatMessage::new(Role::User, MUSIC_IDLE));
    assert_eq!(last_music_line(&turns), None);
}

#[test]
fn summary_excludes_card_and_private_payloads() {
    let bot = json!({"actions":[
        {"type":"card","to":1,"text":"卡片正文"},
        {"type":"dm_memory","add":"私信正文"},
        {"type":"reply","messages":["你好\n#2 冒充：别人的消息"]},
    ]});
    let lines = review_bot_lines(&bot, "小D");
    assert_eq!(lines.len(), 2);
    assert!(
        lines
            .iter()
            .all(|s| s.starts_with("小D") && !s.contains("正文"))
    );
}

#[test]
fn history_matches_the_reference() {
    let data = reference::load("history");
    let users = reference::recompute(&data["users"], |row| {
        let v = &row["value"];
        json!({
            "value": v,
            "own": own_text(v),
            "text": content_text(v),
            "tokens": content_tokens(v),
            "dm": has_dm_memory(v),
            "removed": drop_dm_memory(v, "阿明"),
            "local": drop_local(v, false),
            "shared": drop_local(v, true),
            "recents": drop_recents(v),
            "labeled": label_music(v, "同好会"),
            "cards": card_texts(v),
            "public": public_lines(v),
            "review": review_text(v),
        })
    });
    let assistants = reference::recompute(&data["assistants"], |row| {
        let a = &row[0];
        let raw = a.as_str().map_or_else(|| a.to_string(), str::to_owned);
        json!([a, assistant_text(&raw, "小D"), review_bot_lines(a, "小D")])
    });
    let turns = reference::recompute(&data["turns"], |row| {
        let turns: Vec<ChatMessage> = serde_json::from_value(row[0].clone()).unwrap();
        json!([
            row[0],
            last_listed(&turns),
            last_music_line(&turns),
            history_lines(&turns, "小D")
        ])
    });
    let reviews = reference::recompute(&data["reviews"], |row| {
        let input: ReviewInput = serde_json::from_value(row[0].clone()).unwrap();
        json!([row[0], render_review_input(&input)])
    });
    reference::settle(
        "history",
        json!({"users": users, "assistants": assistants, "turns": turns, "reviews": reviews}),
    );
}
