use dsbot::textutil::{DISCORD_LIMIT, split_for_discord, split_tight};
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
fn a_tight_split_breaks_at_line_ends_then_sentences_then_spaces() {
    for (text, limit, count, expected) in [
        (
            "一二三。四五\n六七八九",
            8,
            9,
            &["一二三。四五", "六七八九"][..],
        ),
        (
            "他说：“走吧。”然后就走了",
            10,
            9,
            &["他说：“走吧。”", "然后就走了"],
        ),
        ("一二三好！说“走。”吧", 9, 9, &["一二三好！", "说“走。”吧"]),
        ("一二。三四？！五", 6, 9, &["一二。", "三四？！五"]),
        ("Go now. Try it all", 14, 9, &["Go now.", "Try it all"]),
        ("aaa v1.5 bbb", 9, 9, &["aaa v1.5", "bbb"]),
        ("aaa bbb ccc", 9, 9, &["aaa bbb", "ccc"]),
        ("一二三四\n\n五六七八九", 8, 9, &["一二三四", "五六七八九"]),
        // 太靠前的换行不用，免得一条只有几个字。
        ("一\n二三四五六七八九", 8, 9, &["一\n二三四五六七", "八九"]),
        ("一二三四五六七", 3, 9, &["一二三", "四五六", "七"]),
        ("  不用切\n", 8, 9, &["不用切"]),
        ("\n ", 8, 9, &[]),
        // 断在句号那里，剩下的两条放不下，只好从中间断。
        (
            "一二三四五。七八九十甲乙丙丁戊",
            8,
            2,
            &["一二三四五。七八", "九十甲乙丙丁戊"],
        ),
        (
            "一二三四五。七八九十甲乙丙丁戊",
            8,
            3,
            &["一二三四五。", "七八九十甲乙丙丁", "戊"],
        ),
    ] {
        assert_eq!(split_tight(text, limit, count), expected, "{text:?}");
    }
}

#[test]
fn a_tight_split_loses_nothing_and_keeps_to_the_count() {
    let letters: Vec<char> = "甲a。”\n .b🐟".chars().collect();
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    let mut seed = 7_u32;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) as usize % n
    };
    for round in 0..3000 {
        let text: String = (0..next(60))
            .map(|_| letters[next(letters.len())])
            .collect();
        let (text, limit) = (text.trim(), 1 + round % 9);
        let fewest = text.chars().count().div_ceil(limit);
        for count in [fewest, fewest + 1] {
            let got = split_tight(text, limit, count);
            assert!(got.len() <= count, "{text:?} 分成了 {got:?}");
            assert!(got.iter().all(|s| (1..=limit).contains(&s.chars().count())));
            assert!(got.iter().all(|s| s.trim() == s), "{got:?}");
            assert_eq!(squash(&got.concat()), squash(text));
        }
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
