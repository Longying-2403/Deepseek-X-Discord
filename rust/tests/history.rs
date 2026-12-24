use dsbot::{
    models::{ChatMessage, Role},
    prompts::{CARDS_HEAD, MUSIC_IDLE},
    render::*,
};
use serde::Deserialize;
use serde_json::{Value, json};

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

#[derive(Deserialize)]
struct UserCase {
    value: Value,
    own: String,
    text: String,
    tokens: u64,
    dm: bool,
    removed: Value,
    local: Value,
    shared: Value,
    recents: Value,
    labeled: Value,
    cards: Vec<String>,
    public: Vec<String>,
    review: Vec<String>,
}

#[derive(Deserialize)]
struct TurnCase(
    Vec<ChatMessage>,
    Option<Vec<String>>,
    Option<String>,
    Vec<String>,
);

#[derive(Deserialize)]
struct Cases {
    users: Vec<UserCase>,
    assistants: Vec<(Value, String, Vec<String>)>,
    turns: Vec<TurnCase>,
    reviews: Vec<(ReviewInput, String)>,
}

#[test]
fn python_reference() {
    let Some(path) = std::env::var_os("DSBOT_HISTORY_CASES") else {
        return;
    };
    let cases: Cases = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(
        !cases.users.is_empty()
            && !cases.turns.is_empty()
            && !cases.assistants.is_empty()
            && !cases.reviews.is_empty()
    );
    let count =
        cases.users.len() + cases.turns.len() + cases.assistants.len() + cases.reviews.len();
    for (i, c) in cases.users.iter().enumerate() {
        let v = &c.value;
        assert_eq!(content_text(v), c.text, "纯文本 {i}");
        assert_eq!(content_tokens(v), c.tokens, "用量 {i}");
        assert_eq!(own_text(v), c.own, "本频道内容 {i}");
        assert_eq!(has_dm_memory(v), c.dm, "私信标记 {i}");
        assert_eq!(drop_dm_memory(v, "阿明"), c.removed, "私信撤回 {i}");
        assert_eq!(drop_local(v, false), c.local, "跨服撤回 {i}");
        assert_eq!(drop_local(v, true), c.shared, "跨服共享卡 {i}");
        assert_eq!(drop_recents(v), c.recents, "外服近况 {i}");
        assert_eq!(label_music(v, "同好会"), c.labeled, "音乐 {i}");
        assert_eq!(card_texts(v), c.cards, "人设卡 {i}");
        assert_eq!(public_lines(v), c.public, "公开发言 {i}");
        assert_eq!(review_text(v), c.review, "整理 {i}");
    }
    for (a, summary, review) in cases.assistants {
        let raw = a.as_str().map_or_else(|| a.to_string(), str::to_owned);
        assert_eq!(assistant_text(&raw, "小D"), summary);
        assert_eq!(review_bot_lines(&a, "小D"), review);
    }
    for TurnCase(turns, listed, music, history) in cases.turns {
        assert_eq!(last_listed(&turns), listed);
        assert_eq!(last_music_line(&turns), music);
        assert_eq!(history_lines(&turns, "小D"), history);
    }
    for (input, expected) in cases.reviews {
        assert_eq!(render_review_input(&input), expected);
    }
    println!("{count} 组历史、隐私与整理结果一致");
}
