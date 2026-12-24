use dsbot::textutil::{DISCORD_LIMIT, split_for_discord};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    text: String,
    limit: Option<usize>,
    expected: Vec<String>,
}

fn check_cases(json: &str) {
    let cases: Vec<Case> = serde_json::from_str(json).expect("无法读取分段样例");
    assert!(!cases.is_empty());
    for case in &cases {
        let parts = split_for_discord(&case.text, case.limit.unwrap_or(DISCORD_LIMIT));
        assert_eq!(parts, case.expected, "样例 {}", case.name);
    }
    println!("{} 条分段样例一致", cases.len());
}

#[test]
fn shared_examples() {
    check_cases(include_str!("../../tests/fixtures/discord_split.json"));
    // 本地只装 Rust 也能测试。CI 额外提供由当前 Python 实现生成的完整回放。
    if let Some(path) = std::env::var_os("DSBOT_SPLIT_CASES") {
        check_cases(&std::fs::read_to_string(path).expect("无法读取 Python 分段结果"));
    }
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
