use std::sync::atomic::{AtomicUsize, Ordering};

use dsbot::textutil::{
    Said, clean_custom_emoji, clean_text, one_line, quote_tokens, quoted_cards, quotes_card,
    render_custom_emoji, touches_card, truncate, typing_delay, typing_delay_with_factor,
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
