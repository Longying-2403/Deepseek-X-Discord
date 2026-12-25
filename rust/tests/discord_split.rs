use dsbot::textutil::{DISCORD_LIMIT, split_for_discord};
use serde_json::json;

mod reference;

#[test]
fn split_messages_match_the_reference() {
    let cases = reference::recompute(&reference::load("split"), |case| {
        let limit = case["limit"].as_u64().map_or(DISCORD_LIMIT, |n| n as usize);
        let mut case = case.clone();
        case["expected"] = json!(split_for_discord(case["text"].as_str().unwrap(), limit));
        case
    });
    reference::settle("split", cases);
}

#[test]
fn discord_boundary_counts_characters() {
    let exact = format!("{}🐟", "甲".repeat(1999));
    assert_eq!(split_for_discord(&exact, DISCORD_LIMIT), [exact.as_str()]);
    let long = format!("{exact}🐟");
    assert_eq!(
        split_for_discord(&long, DISCORD_LIMIT),
        [exact.as_str(), "🐟"]
    );
}

#[test]
fn code_language_is_preserved_only_up_to_32_characters() {
    for len in [32, 33] {
        let language = "语".repeat(len);
        let line = "甲".repeat(1200);
        let text = format!("```{language}\n{line}\n{line}\n```");
        let reopened = if len == 32 { &language[..] } else { "" };
        assert_eq!(
            split_for_discord(&text, DISCORD_LIMIT),
            [
                format!("```{language}\n{line}\n```"),
                format!("```{reopened}\n{line}\n```"),
            ]
        );
    }
}
