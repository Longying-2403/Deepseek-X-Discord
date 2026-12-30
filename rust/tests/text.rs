use std::sync::atomic::{AtomicUsize, Ordering};

use dsbot::models::CustomEmoji;
use dsbot::textutil::{
    Said, clean_custom_emoji, clean_text, custom_emojis, note_emojis, one_line, quote_tokens,
    quoted_cards, quotes_card, render_custom_emoji, strip_emoji_notes, touches_card, truncate,
    typing_delay, typing_delay_with_factor,
};
use serde_json::{Value, json};

mod reference;

#[test]
fn whitespace_and_multibyte_boundaries() {
    assert_eq!(one_line("甲 \x1f 乙丙", 3), "甲 …");
    assert_eq!(truncate("甲🐟乙", 2), "甲🐟…（太长，后面省略）");
    assert_eq!(typing_delay("短", 3.0, 2.0, 10.0), 2.0);
    assert_eq!(typing_delay(&"长".repeat(300), 3.0, 2.0, 10.0), 10.0);
}

#[test]
fn emoji_order_and_verbatim_code() {
    let lookup = [("DogE", "<:DogE:12345>"), ("doge", "<a:doge:23456>")];
    assert_eq!(clean_custom_emoji("哈<a:跳舞:12345>"), "哈:跳舞:");
    assert_eq!(
        render_custom_emoji("`:doge:`:DOGE: :doge: <a:doge:23456>", &lookup),
        "`:doge:`<:DogE:12345> <a:doge:23456> <a:doge:23456>"
    );
    // 两个同名的，和名单、加反应一样用排在前面的。
    let twins = [("cat", "<:cat:1>"), ("cat", "<:cat:2>"), ("Cat", "")];
    assert_eq!(
        render_custom_emoji(":cat: :CAT:", &twins),
        "<:cat:1> <:cat:1>"
    );
}

#[test]
fn emoji_notes_go_after_the_first_mention_and_come_off_again() {
    let raw = "<:哭:11111> <a:dance:22222><:哭:33333> <:哭:11111> <:短:1> :普通:";
    let mut found = custom_emojis(raw);
    let seen: Vec<_> = found.iter().map(|e| (e.name.as_str(), e.id)).collect();
    // 名字一样的分不出是哪一个，只认第一个。
    assert_eq!(seen, [("哭", 11111), ("dance", 22222)]);
    let text = clean_custom_emoji(raw);
    assert_eq!(note_emojis(text.clone(), &found), text);
    found[1].note = "转圈的猫".into();
    assert_eq!(
        note_emojis(text.clone(), &found),
        ":哭: :dance:〔转圈的猫〕:哭: :哭: <:短:1> :普通:"
    );
    found[0].note = "流泪".into();
    // 登记的顺序和出现的顺序不同也一样。
    found.reverse();
    let noted = note_emojis(text.clone(), &found);
    assert_eq!(
        noted,
        ":哭:〔流泪〕 :dance:〔转圈的猫〕:哭: :哭: <:短:1> :普通:"
    );
    assert_eq!(strip_emoji_notes(&noted), text);
    // 截掉了、改掉了的不附。
    assert_eq!(note_emojis("没有了".into(), &found), "没有了");

    let many: String = (10000..10050).map(|n| format!("<:e{n}:{n}>")).collect();
    assert_eq!(custom_emojis(&many).len(), 12);
    let id = u64::MAX;
    let last = CustomEmoji {
        id,
        name: "x".into(),
        ..Default::default()
    };
    assert_eq!(custom_emojis(&format!("<:x:{id}>")), [last]);
    assert!(custom_emojis("<:x:9999999999999999999999999>").is_empty());
}

#[test]
fn only_notes_right_after_an_emoji_are_removed() {
    for (text, plain) in [
        ("好耶 :cat: 〔跳舞的猫〕！", "好耶 :cat:！"),
        (":a:〔甲〕:b:〔乙〕", ":a::b:"),
        ("〔@你〕 你好〔真的〕", "〔@你〕 你好〔真的〕"),
        (":cat:〔没写完", ":cat:〔没写完"),
        (":cat:〔换\n行〕", ":cat:〔换\n行〕"),
        ("12:30〔晚上〕", "12:30〔晚上〕"),
    ] {
        assert_eq!(strip_emoji_notes(text), plain);
    }
}

#[test]
fn card_tokens_and_public_context() {
    assert_eq!(
        quote_tokens("Ｈｅｌｌｏ Straße 妳 ね 고 🐟"),
        ["hello", "strasse", "他", "ね", "고"]
    );
    let card = "我在戏里是一只叫奶糖的猫娘，说话会带喵。";
    let quoted = "她在戲裡是一隻叫奶糖的貓娘，說話會帶喵。";
    let calls = AtomicUsize::new(0);
    let said = Said::new(|| {
        calls.fetch_add(1, Ordering::Relaxed);
        ["今天吃什么"]
    });
    assert!(!quotes_card("今天的天气是晴天，适合去骑车", &[card], &said));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(quotes_card(quoted, &[card], &said));
    assert!(!touches_card(quoted, &[card], &said.plus([card])));
    assert_eq!(quoted_cards(quoted, &[card, card], &said), [card]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn text_and_cards_match_the_reference() {
    let data = reference::load("text");
    let lookup: Vec<(String, String)> = serde_json::from_value(data["lookup"].clone()).unwrap();
    let list = |v: &Value| -> Vec<String> { serde_json::from_value(v.clone()).unwrap() };
    let texts = reference::recompute(&data["texts"], |case| {
        let text = case["text"].as_str().unwrap();
        assert_eq!(clean_text(text), text);
        let limit = case["limit"].as_u64().unwrap() as usize;
        let (cps, factor) = (case["cps"].as_f64(), case["factor"].as_f64());
        let delay = typing_delay_with_factor(text, cps.unwrap(), 0.5, 30., factor.unwrap());
        json!({
            "text": text,
            "limit": limit,
            "cps": case["cps"],
            "factor": case["factor"],
            "delay": delay,
            "clean": clean_custom_emoji(text),
            "rendered": render_custom_emoji(text, &lookup),
            "line": one_line(text, limit),
            "truncated": truncate(text, limit),
            "tokens": quote_tokens(text),
        })
    });
    let cards = reference::recompute(&data["cards"], |case| {
        let text = case["text"].as_str().unwrap();
        let (cards, public) = (list(&case["cards"]), list(&case["public"]));
        let cards: Vec<_> = cards.iter().map(String::as_str).collect();
        let said = Said::new(|| &public);
        let matches = quoted_cards(text, &cards, &said);
        assert_eq!(quotes_card(text, &cards, &said), !matches.is_empty());
        json!({
            "text": text,
            "cards": cards,
            "public": public,
            "matches": matches,
            "touches": touches_card(text, &cards, &said),
        })
    });
    reference::settle(
        "text",
        json!({"lookup": lookup, "texts": texts, "cards": cards}),
    );
}
