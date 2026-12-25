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

// 单凭这些字词凑成的一串，比如“不知道怎么”“今天晚上”“good morning”，认不出是在引用谁。
const COMMON: &str = "的了是不我你您他她它们在有没这那哪个一两几些点什么怎样为就都也还又再才只和跟或但而因所以如果虽然\
吗呢吧啊呀哦噢嗯哈嘿呵嘛啦哎唉喔诶欸会能可得地着过被把让给对从到向往比更最很太真挺好多少大小上下里外前后中间\
来去出进起开说讲问答想知道觉看见听做用行成完事情时候现今明昨天晚早日年月周末号分人家自己别谁意思谢请帮感应该定\
其实已经直当次种等找叫喜欢爱怕吃喝玩睡买要东西快慢先钱";
const COMMON_WORDS: &str = " the and for you your are was were have has had not but this that with what how why who when where \
which can could will would should about just like get got going from they them there here she his her him our out all any one \
some see know think good morning night today tomorrow tonight yes yeah thanks thank really very too now then than more much \
been being because want need make made time day people thing things something anything everyone someone please sorry right \
okay sure also only even still well let its did does done doing say said tell back over into after before again never always ";

/// 型号的样子：只有一段数字，最多四位，前后可以有字母。1080p、4090、win11、iphone15pro 到处都有。
/// 4k60fps 这样的画质也算。数字和字母来回穿插的才像密码。
static MODEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[a-z]*[0-9]{1,4}[a-z]*|[0-9]{1,4}[kp][0-9]{2,3}(?:fps|hz)?)$").unwrap()
});

/// 一个词有多好认。常用字词 1 分，别的汉字 2 分，英文按长短，号码和密码单独拿出来就认得。
/// secret 是这条消息在说密码、暗号之类，里面的数字再短也认得。
fn token_weight(token: &str, secret: bool) -> usize {
    let n = token.chars().count();
    if token.contains(|c: char| c.is_ascii_digit()) {
        let plain = n == 4 && (token.starts_with("19") || token.starts_with("20"));
        return match n {
            1 => 1,
            _ if secret && n >= 3 => 8,
            2..=3 => 2,
            _ if plain || token.ends_with("00") => 2,
            _ if MODEL.is_match(token) => 5,
            _ => 8,
        };
    }
    let first = token.chars().next().unwrap_or_default();
    if n == 1 && !first.is_ascii() {
        // 平假名多半是语法成分。
        let common = COMMON.contains(first) || matches!(first, '\u{3040}'..='\u{309f}');
        return if common { 1 } else { 2 };
    }
    match n {
        0..=2 => 1,
        _ if COMMON_WORDS.contains(&format!(" {token} ")) => 1,
        3..=5 => 3,
        _ => 6,
    }
}

/// 一串词合起来有多好认。重复的只算一次，“哈哈哈哈”再长也不算。
pub(crate) fn recognizable<'a>(
    tokens: impl IntoIterator<Item = &'a String>,
    secret: bool,
) -> usize {
    let seen: HashSet<_> = tokens.into_iter().collect();
    seen.into_iter().map(|t| token_weight(t, secret)).sum()
}

/// 这句话是不是在说密码、暗号之类。
pub(crate) fn names_secret(words: &[String]) -> bool {
    let text = words.concat();
    let marks = ["密码", "口令", "暗号", "验证码", "密钥", "门禁"];
    // pin 和 code 平时也这么说，后面紧跟着四位以上的数字才算。
    let number = |w: &String| w.len() >= 4 && w.bytes().all(|b| b.is_ascii_digit());
    marks.iter().any(|s| text.contains(s))
        || words.iter().enumerate().any(|(i, w)| match w.as_str() {
            "password" | "passcode" | "pwd" => true,
            "pin" | "code" => words[i + 1..].iter().take(3).any(number),
            _ => false,
        })
}

/// 消息撤回保留原来的人称，避免把提问中的“我”当成引文里的“你”。繁体和简体算同一个字。
pub(crate) fn message_tokens(text: &str) -> Vec<String> {
    let simple = |c| T2S.get(&c).copied().unwrap_or(c);
    let normalized: String = text.nfkc().default_case_fold().map(simple).collect();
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
