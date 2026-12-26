//! 点歌时的文字：话里的 B站链接、给搜到的视频排序、队列里的编号和歌名。
use regex::{Captures, Regex};
use std::{collections::HashSet, sync::LazyLock};
use url::Url;

/// 短链接，要跟着跳转才知道是哪个视频。
pub(super) const SHORT_HOSTS: [&str; 2] = ["b23.tv", "bili2233.cn"];

const BV: &str = "[Bb][Vv][0-9A-Za-z]{10}";

fn pattern(text: &str) -> Regex {
    Regex::new(&format!("(?i){text}")).expect("固定的规则")
}
static VIDEO_LINK: LazyLock<Regex> = LazyLock::new(|| {
    // 有的地区会跳到带语言的网址，比如 bilibili.com/en/video/…
    let language = "[a-z]{2}(?:-[a-z]{2,4})?";
    pattern(&format!(
        r#"(?:https?://)?(?:www\.|m\.)?bilibili\.com/(?:{language}/)?video/(?:{BV}|av[0-9]+)[^\s<>"'）)】」]*"#
    ))
});
static FESTIVAL_LINK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r#"(?:https?://)?(?:www\.)?bilibili\.com/festival/[^\s<>"']*?[?&]bvid=({BV})"#
    ))
});
static SHORT_LINK: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:https?://)?(b23\.tv|bili2233\.cn)/([0-9A-Za-z]+)"));
static BARE_ID: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("{BV}|av[0-9]{{5,12}}")));
static VIDEO_ID: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("/video/({BV}|av[0-9]+)")));

/// 前面不能紧挨着字母、数字、点之类的，那样是别的网址、别的域名的一部分。前面是中文可以。
fn starts_a_link(before: Option<char>) -> bool {
    before.is_none_or(|c| !(c.is_ascii_alphanumeric() || "._@/-".contains(c)))
}

/// 找出所有符合的地方。fits 看前后各一个字，不合适就从下一个字接着找。
fn find_all<'t>(
    pattern: &Regex,
    text: &'t str,
    fits: impl Fn(Option<char>, Option<char>) -> bool,
) -> Vec<Captures<'t>> {
    let (mut found, mut at) = (Vec::new(), 0);
    while let Some(hit) = pattern.captures_at(text, at) {
        let all = hit.get(0).expect("整个匹配");
        let before = text[..all.start()].chars().next_back();
        if fits(before, text[all.end()..].chars().next()) {
            at = all.end();
            found.push(hit);
        } else {
            at = all.start() + text[all.start()..].chars().next().map_or(1, char::len_utf8);
        }
    }
    found
}
fn links<'t>(pattern: &Regex, text: &'t str) -> Vec<Captures<'t>> {
    find_all(pattern, text, |before, _| starts_a_link(before))
}

fn parsed(address: &str) -> Option<Url> {
    let scheme = if address.contains("://") {
        ""
    } else {
        "https://"
    };
    Url::parse(&format!("{scheme}{address}")).ok()
}

/// B站视频链接换成统一的写法，分 P 的留着 ?p=。不是视频链接返回 None。
pub(super) fn canonical(address: &str) -> Option<String> {
    let id = &VIDEO_ID.captures(address)?[1];
    let kind = if id[..2].eq_ignore_ascii_case("av") {
        "av"
    } else {
        "BV"
    };
    let query = address.split_once('?').map_or("", |(_, query)| query);
    let query = query.split('#').next().unwrap_or_default();
    let page = url::form_urlencoded::parse(query.as_bytes()).find(|(key, _)| key == "p");
    let page = page
        .and_then(|(_, page)| page.parse::<u32>().ok())
        .filter(|p| *p > 1);
    let page = page.map_or(String::new(), |page| format!("?p={page}"));
    Some(format!(
        "https://www.bilibili.com/video/{kind}{}{page}",
        &id[2..]
    ))
}

/// 统一写法的链接里的 BV 号或者 av 号，和第几个分 P。
pub(super) fn video(link: &str) -> Option<(&str, usize)> {
    let id = VIDEO_ID.captures(link)?.get(1)?.as_str();
    let page = link
        .split_once("?p=")
        .and_then(|(_, page)| page.parse().ok());
    Some((id, page.unwrap_or(1)))
}

pub(super) fn host(address: &str) -> String {
    let host = parsed(address).and_then(|url| url.host_str().map(str::to_lowercase));
    host.unwrap_or_default()
}
pub(super) fn is_short(address: &str) -> bool {
    SHORT_HOSTS.contains(&host(address).as_str())
}

/// 话里所有的 B站视频和短链接，按出现的顺序，不重复。只写了 BV 号、av 号也算。
pub(super) fn all_links(text: &str) -> Vec<String> {
    let mut found: Vec<(usize, usize, String)> = Vec::new();
    let mut add = |hit: &Captures, link: Option<String>| {
        let all = hit.get(0).expect("整个匹配");
        // 已经算在前面那个链接里了，比如链接里的 BV 号
        let taken =
            |(start, end, _): &(usize, usize, String)| (*start..*end).contains(&all.start());
        if let Some(link) = link.filter(|_| !found.iter().any(taken)) {
            found.push((all.start(), all.end(), link));
        }
    };
    for hit in links(&VIDEO_LINK, text) {
        add(&hit, canonical(&hit[0]));
    }
    for hit in links(&FESTIVAL_LINK, text) {
        add(&hit, canonical(&format!("/video/{}", &hit[1])));
    }
    for hit in links(&SHORT_LINK, text) {
        add(
            &hit,
            Some(format!("https://{}/{}", hit[1].to_lowercase(), &hit[2])),
        );
    }
    let alone = |before: Option<char>, after: Option<char>| {
        before.is_none_or(|c| !(c.is_ascii_alphanumeric() || "/=".contains(c)))
            && after.is_none_or(|c| !c.is_ascii_alphanumeric())
    };
    for hit in find_all(&BARE_ID, text, alone) {
        add(&hit, canonical(&format!("/video/{}", &hit[0])));
    }
    found.sort();
    let mut seen = HashSet::new();
    let links = found.into_iter().map(|(_, _, link)| link);
    links.filter(|link| seen.insert(link.clone())).collect()
}

/// 两个短字符串差了几个字。
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let changed = corner + usize::from(x != *y);
            corner = row[j + 1];
            row[j + 1] = changed.min(row[j] + 1).min(corner + 1);
        }
    }
    row[b.len()]
}

/// 模型抄链接、BV 号可能抄错一两个字：和叫它的那条消息里的某个链接只差一点时，用消息里的。
/// 完全一样，或者差得多（说的是别的视频，比如“放 #12 发的那个”），就照它的。
pub fn pick_link(query: &str, message: &str) -> String {
    let given = all_links(query).into_iter().next();
    let links = all_links(message);
    let Some(given) = given.filter(|link| !links.contains(link)) else {
        return query.into();
    };
    let mut close = links.into_iter().filter(|link| distance(link, &given) <= 2);
    match (close.next(), close.next()) {
        (Some(link), None) => link,
        _ => query.into(),
    }
}

/// 话里有链接、但不是能放的 B站视频时，放不了的原因。
pub(super) fn unsupported(text: &str) -> Option<&'static str> {
    static OTHERS: LazyLock<[(Regex, &str); 3]> = LazyLock::new(|| {
        [
            (
                pattern(r"(?:https?://)?live\.bilibili\.com/"),
                "这是直播，直播不放",
            ),
            (
                pattern(r"(?:https?://)?(?:[a-z0-9-]+\.)*(?:youtube\.com|youtu\.be)/"),
                "现在只能放 B站的，YouTube 的放不了",
            ),
            (
                pattern(r"(?:https?://)?(?:[a-z0-9-]+\.)*bilibili\.com/"),
                "这个 B站链接不是单个视频（番剧、空间、合集这些放不了），发 bilibili.com/video/… 的视频链接",
            ),
        ]
    });
    static ANY: LazyLock<Regex> = LazyLock::new(|| pattern(r"https?://\S+|www\.\S+"));
    static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?:[A-Za-z0-9-]+\.)+(?:com|cn|net|org|tv|io|me|cc|co|jp|tw|hk|kr|uk|info|xyz|top|app|dev|fm|so|ly|be|gg|site|link)/\S*",
        )
    });
    let known = OTHERS
        .iter()
        .find(|(pattern, _)| !links(pattern, text).is_empty());
    if let Some((_, why)) = known {
        return Some(why);
    }
    let apart =
        |before: Option<char>, _| before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '@'));
    let any = ANY.is_match(text) || !find_all(&DOMAIN, text, apart).is_empty();
    any.then_some("只能放 B站的视频链接")
}

/// 不是原曲的常见标题字样，排在后面。点歌时自己就这么说的不算。
const NOT_ORIGINAL: &[&str] = &[
    "翻唱",
    "cover",
    "伴奏",
    "纯音乐",
    "钢琴",
    "吉他",
    "指弹",
    "尤克里里",
    "教学",
    "教程",
    "reaction",
    "鬼畜",
    "片段",
    "合集",
    "串烧",
    "循环",
    "一小时",
    "1小时",
    "十小时",
    "10小时",
    "抖音",
    "混剪",
    "改编",
    "remix",
    "dj",
    "试听",
    "铃声",
    "卡拉ok",
    "ktv",
    "翻弹",
    "翻跳",
    "舞蹈",
    "解说",
    "盘点",
    "手书",
    // 讲这首歌的视频，标题里带着歌名，其实不是歌
    "分析",
    "解析",
    "讲解",
    "赏析",
    "解读",
    "乐理",
    "评测",
    "测评",
    "演奏",
];
const LIVE_VERSION: &[&str] = &["live", "现场", "演唱会"];
const ORIGINAL: &[&str] = &["官方", "official", "mv", "原唱", "完整版"];

/// 按标题给找到的 B站视频排序，去掉不是视频的网页和重复的。results 是网址和标题，标题可以是空的。
pub fn rank(query: &str, results: &[(String, String)]) -> Vec<String> {
    let query = query.to_lowercase();
    let mut seen = HashSet::new();
    let mut scored = Vec::new();
    for (address, title) in results {
        let Some(link) = canonical(address).filter(|link| seen.insert(link.clone())) else {
            continue;
        };
        let title = title.to_lowercase();
        let count = |words: &[&str]| {
            let words = words
                .iter()
                .filter(|w| title.contains(**w) && !query.contains(**w));
            words.count() as f64
        };
        let mut score = 0.;
        for word in query.split_whitespace() {
            score += if title.contains(word) {
                10.
            } else {
                // “周杰伦晴天”对“周杰伦《晴天》”，两个字两个字地比
                let letters: Vec<char> = word.chars().collect();
                let pairs: HashSet<String> = letters.windows(2).map(String::from_iter).collect();
                let hits = pairs
                    .iter()
                    .filter(|pair| title.contains(pair.as_str()))
                    .count();
                8. * hits as f64 / pairs.len().max(1) as f64
            };
        }
        score -= 6. * count(NOT_ORIGINAL) + 3. * count(LIVE_VERSION);
        score += 2. * ORIGINAL.iter().filter(|w| title.contains(**w)).count() as f64;
        scored.push((score, link));
    }
    // 一样的照原来的顺序
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().map(|(_, link)| link).collect()
}

/// 1:02:03
pub(super) fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

const RANGE: &str = "-~～—–到至";
const MAX_RANGE: i64 = 100;

/// 队列里的编号：“2”“第2首”“#2”“第二首”“2 3”“2、5 和 7”“2-4”“第 2 到第 4 首”都认，“最后一首”“-1”是 -1。
/// 不全是编号（比如歌名）就是 None。中文数字要带“第”或者“首”，只写“七”可能是歌名。
pub(super) fn positions(text: &str) -> Option<Vec<i64>> {
    static SEPARATORS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s,，、;；/]+|和|跟|还有|以及").unwrap());
    static SPAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            "^第?([0-9]{{1,4}})[首号]?[{RANGE}]第?([0-9]{{1,4}})[首号]?$"
        ))
        .unwrap()
    });
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[#＃]?第?(-?[0-9]{1,4})(?:首|号|\.)?$").unwrap());
    static CHINESE: LazyLock<Regex> = LazyLock::new(|| {
        let digits = "[一二两三四五六七八九十]{1,3}";
        Regex::new(&format!("^(?:第({digits})(?:首|号)?|({digits})(?:首|号))$")).unwrap()
    });
    let text = close_up(text.trim());
    let mut found = Vec::new();
    for part in SEPARATORS.split(&text).filter(|part| !part.is_empty()) {
        let last = [
            "最后",
            "最后一首",
            "最后那首",
            "最后面那首",
            "倒数第一首",
            "last",
        ];
        if last.contains(&part.to_lowercase().as_str()) {
            found.push(-1);
        } else if let Some(span) = SPAN.captures(part) {
            let (a, b): (i64, i64) = (span[1].parse().ok()?, span[2].parse().ok()?);
            let (low, high) = (a.min(b), a.max(b));
            if low < 1 || high - low >= MAX_RANGE {
                return None;
            }
            found.extend(low..=high);
        } else if let Some(number) = NUMBER.captures(part) {
            found.push(number[1].parse().ok()?);
        } else {
            let hit = CHINESE.captures(part)?;
            found.push(chinese(hit.get(1).or(hit.get(2))?.as_str())?);
        }
    }
    (!found.is_empty()).then_some(found)
}

/// “第 2 首”“2 号”“2 - 4”里的空格去掉，全角数字换成普通的。
fn close_up(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if !c.is_whitespace() {
            out.push(match c {
                '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
                _ => c,
            });
            rest = &rest[c.len_utf8()..];
            continue;
        }
        rest = rest.trim_start();
        let before = out.chars().next_back();
        let after = rest.chars().next();
        let glued = before.is_some_and(|c| c == '第' || RANGE.contains(c))
            || after.is_some_and(|c| "首号".contains(c) || RANGE.contains(c));
        if !glued {
            out.push(' ');
        }
    }
    out
}

/// 一到九十九。
fn chinese(text: &str) -> Option<i64> {
    let digit = |text: &str| {
        let digits = "一二三四五六七八九"
            .chars()
            .position(|c| text.starts_with(c));
        let digit = digits.map(|i| i as i64 + 1).or((text == "两").then_some(2));
        digit.filter(|_| text.chars().count() == 1)
    };
    let Some((tens, ones)) = text.split_once('十') else {
        return digit(text);
    };
    let tens = if tens.is_empty() { 1 } else { digit(tens)? };
    let ones = if ones.is_empty() { 0 } else { digit(ones)? };
    Some(tens * 10 + ones)
}

/// 比歌名用：不分大小写，去掉空格、标点和书名号。
pub(super) fn squash(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// 要删的歌名对得上这首吗：去掉空格、标点以后整个是标题的一部分，或者每个词都在标题、UP主里。
/// 只有一个字的要和整个标题一样，按词对的时候也要有不止一个字的词，不然“雨”会对上一大堆。
/// 只有数字的要在标题里单独写着，“2005”里的“5”不算。
pub(super) fn title_matches(query: &str, title: &str, uploader: &str) -> bool {
    let wanted = squash(query);
    if wanted.is_empty() {
        return false;
    }
    if wanted.chars().all(char::is_numeric) {
        let title = title.to_lowercase();
        let plain = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric());
        return title.match_indices(&wanted).any(|(at, _)| {
            plain(title[..at].chars().next_back())
                && plain(title[at + wanted.len()..].chars().next())
        });
    }
    let (title, uploader) = (squash(title), squash(uploader));
    if wanted.chars().count() == 1 {
        return title == wanted;
    }
    if title.contains(&wanted) {
        return true;
    }
    let words: Vec<_> = query
        .split_whitespace()
        .map(squash)
        .filter(|w| !w.is_empty())
        .collect();
    words.len() > 1
        && words.iter().any(|w| w.chars().count() > 1)
        && words
            .iter()
            .all(|w| title.contains(w) || uploader.contains(w))
}
