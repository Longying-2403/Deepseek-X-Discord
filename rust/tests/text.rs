use std::sync::atomic::{AtomicUsize, Ordering};

use dsbot::textutil::{
    Said, clean_custom_emoji, clean_text, one_line, quote_tokens, quoted_cards, quotes_card,
    render_custom_emoji, touches_card, truncate, typing_delay, typing_delay_with_factor,
};
use serde::Deserialize;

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

#[derive(Deserialize)]
struct Cases {
    lookup: Vec<(String, String)>,
    texts: Vec<TextCase>,
    cards: Vec<CardCase>,
}

#[derive(Deserialize)]
struct TextCase {
    text: String,
    limit: usize,
    cps: f64,
    factor: f64,
    delay: f64,
    clean: String,
    rendered: String,
    line: String,
    truncated: String,
    tokens: Vec<String>,
}

#[derive(Deserialize)]
struct CardCase {
    text: String,
    cards: Vec<String>,
    public: Vec<String>,
    matches: Vec<String>,
    touches: bool,
}

#[test]
fn compare_python_text_and_cards() {
    let Some(path) = std::env::var_os("DSBOT_TEXT_CASES") else {
        return;
    };
    let cases: Cases = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!cases.texts.is_empty() && !cases.cards.is_empty());
    for (i, case) in cases.texts.iter().enumerate() {
        let text = &case.text;
        assert_eq!(clean_text(text), text, "text {i}");
        assert_eq!(clean_custom_emoji(text), case.clean, "text {i}");
        assert_eq!(
            render_custom_emoji(text, &cases.lookup),
            case.rendered,
            "text {i}"
        );
        assert_eq!(one_line(text, case.limit), case.line, "text {i}");
        assert_eq!(truncate(text, case.limit), case.truncated, "text {i}");
        assert_eq!(quote_tokens(text), case.tokens, "text {i}");
        let delay = typing_delay_with_factor(text, case.cps, 0.5, 30.0, case.factor);
        assert!((delay - case.delay).abs() < 1e-12, "text {i}");
    }
    for (i, case) in cases.cards.iter().enumerate() {
        let cards: Vec<_> = case.cards.iter().map(String::as_str).collect();
        let said = Said::new(|| &case.public);
        assert_eq!(
            quoted_cards(&case.text, &cards, &said),
            case.matches,
            "card {i}"
        );
        assert_eq!(
            quotes_card(&case.text, &cards, &said),
            !case.matches.is_empty(),
            "card {i}"
        );
        assert_eq!(
            touches_card(&case.text, &cards, &said),
            case.touches,
            "card {i}"
        );
    }
    println!(
        "{} 组文本和 {} 组人设卡一致",
        cases.texts.len(),
        cases.cards.len()
    );
}
