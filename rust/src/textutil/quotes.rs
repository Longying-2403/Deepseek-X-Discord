//! 对照 dsbot/textutil.py，在发送消息和写入记忆前检查是否照念了人设卡。

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use caseless::Caseless;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const QUOTE_GRAM: usize = 8;
pub const QUOTE_RUN: usize = 16;
pub const QUOTE_TOTAL: usize = 32;
pub const QUOTE_MIN: usize = 10;

// 两端共用一份来自 OpenCC 的字表。编译时嵌入源文本，运行时无需 Python。
static T2S: LazyLock<HashMap<char, char>> = LazyLock::new(|| {
    let pairs = include_str!("../../../dsbot/hanzi.py")
        .split_once("_PAIRS = (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .expect("缺少繁简字表 _PAIRS")
        .0;
    let mut chars = pairs
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .flat_map(|line| {
            line.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .expect("繁简字表应为双引号包围的连续字对")
                .chars()
        });
    let mut map = HashMap::new();
    while let Some(traditional) = chars.next() {
        map.insert(traditional, chars.next().expect("繁简字表应成对"));
    }
    assert!(!map.is_empty());
    map
});

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    // 这些区间里的每个字符独立计数，其余语言按连续字母和数字分词。
    const CJK: &str = r"\x{3040}-\x{30ff}\x{3400}-\x{4dbf}\x{4e00}-\x{9fff}\x{ac00}-\x{d7af}\x{f900}-\x{faff}\x{20000}-\x{3134f}";
    Regex::new(&format!(r"[{CJK}]|[[\pL\pN]--[{CJK}]]+")).unwrap()
});

/// 消息撤回保留原来的人称，避免把提问中的“我”当成引文里的“你”。
pub(crate) fn message_tokens(text: &str) -> Vec<String> {
    let normalized: String = text.nfkc().default_case_fold().collect();
    TOKEN
        .find_iter(&normalized)
        .map(|m| m.as_str().to_owned())
        .collect()
}

pub fn quote_tokens(text: &str) -> Vec<String> {
    let normalized: String = text
        .nfkc()
        .default_case_fold()
        .map(|c| match T2S.get(&c).copied().unwrap_or(c) {
            '我' | '你' | '妳' | '您' | '她' | '它' | '牠' | '祂' => '他',
            c => c,
        })
        .collect();
    TOKEN
        .find_iter(&normalized)
        .map(|m| m.as_str().to_owned())
        .collect()
}

fn grams(tokens: &[String]) -> impl Iterator<Item = String> {
    // 词本身没有空格，保留分隔可区分 ["a","bc"] 和 ["ab","c"]。
    tokens.windows(QUOTE_GRAM).map(|window| window.join(" "))
}

fn public_grams(lines: impl IntoIterator<Item = impl AsRef<str>>) -> HashSet<String> {
    let mut result = HashSet::new();
    for line in lines {
        result.extend(grams(&quote_tokens(line.as_ref())));
    }
    result
}

type MakeGrams<'a> = Box<dyn FnOnce() -> HashSet<String> + Send + 'a>;

/// 一轮中已经公开说过的话。只有命中卡片时才取出原话并切词。
pub struct Said<'a> {
    grams: LazyLock<HashSet<String>, MakeGrams<'a>>,
}

impl<'a> Said<'a> {
    pub fn new<I>(make: impl FnOnce() -> I + Send + 'a) -> Self
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        Self {
            grams: LazyLock::new(Box::new(move || public_grams(make()))),
        }
    }

    /// 本轮再排除一些原话，不改变其他检查使用的公开范围。
    pub fn plus<'b, I>(&'b self, lines: I) -> Said<'b>
    where
        I: IntoIterator + Send + 'b,
        I::Item: AsRef<str>,
    {
        Said {
            grams: LazyLock::new(Box::new(move || {
                let mut all = public_grams(lines);
                all.extend(self.grams.iter().cloned());
                all
            })),
        }
    }
}

impl Default for Said<'_> {
    fn default() -> Self {
        Self::new(std::iter::empty::<&str>)
    }
}

/// 找出被照念的卡，保持输入顺序。重复的片段只记在卡上第一次出现的位置。
pub fn quoted_cards<'a>(text: &str, cards: &[&'a str], said: &Said<'_>) -> Vec<&'a str> {
    matches(text, cards, said, false).collect()
}

pub fn quotes_card(text: &str, cards: &[&str], said: &Said<'_>) -> bool {
    matches(text, cards, said, false).next().is_some()
}

/// 已经在记忆里出现过的卡，新增一小段原文也要拦截。
pub fn touches_card(text: &str, cards: &[&str], said: &Said<'_>) -> bool {
    matches(text, cards, said, true).next().is_some()
}

fn matches<'a, 'b>(
    text: &str,
    cards: &'b [&'a str],
    said: &'b Said<'_>,
    any_fragment: bool,
) -> impl Iterator<Item = &'a str> + 'b {
    let fragments: Vec<_> = grams(&quote_tokens(text)).collect();
    let mut seen = HashSet::new();
    cards.iter().copied().filter(move |&card| {
        if fragments.is_empty() || !seen.insert(card) {
            return false;
        }
        let tokens = quote_tokens(card);
        let n = tokens.len();
        if n < QUOTE_MIN {
            return false;
        }
        let mut own = HashMap::new();
        for (i, gram) in grams(&tokens).enumerate() {
            own.entry(gram).or_insert(i);
        }

        let enough = (n * 3 / 4).clamp(QUOTE_RUN, QUOTE_TOTAL);
        let mut streak = 0;
        let mut covered = HashSet::new();
        for gram in &fragments {
            let Some(&pos) = own.get(gram).filter(|_| !said.grams.contains(gram)) else {
                streak = 0;
                continue;
            };
            streak += 1;
            if any_fragment || streak + QUOTE_GRAM > n.min(QUOTE_RUN) {
                return true;
            }
            covered.extend(pos..pos + QUOTE_GRAM);
            if covered.len() >= enough {
                return true;
            }
        }
        false
    })
}
