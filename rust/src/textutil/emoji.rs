use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::models::CustomEmoji;
use caseless::Caseless;
use regex::Regex;

/// 一条消息里最多给几个表情附说明。整屏都是表情时，写多了也没用。
const MAX_NOTED: usize = 12;

// Python 的 \w 对应字母、数字和下划线，不包含组合标记、连接符等。
static CUSTOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<a?:([\pL\pN_]{1,64}):(\d{5,25})>").unwrap());
static NOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(:[\pL\pN_]{1,64}:) ?〔[^〔〕\n]*〕").unwrap());
static SHORTCODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":([A-Za-z0-9_]{2,32}):").unwrap());
static CODE_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```|`[^`\n]*`").unwrap());

pub fn clean_custom_emoji(text: &str) -> String {
    CUSTOM.replace_all(text, ":$1:").into_owned()
}

/// 原文里的服务器表情，按出现的先后。同名的只留第一个：正文里只剩名字，分不出是哪一个。
pub fn custom_emojis(text: &str) -> Vec<CustomEmoji> {
    let mut found: Vec<CustomEmoji> = Vec::new();
    for caps in CUSTOM.captures_iter(text) {
        if found.len() == MAX_NOTED {
            break;
        }
        if let Ok(id) = caps[2].parse()
            && !found.iter().any(|e| e.name == caps[1])
        {
            found.push(CustomEmoji {
                id,
                name: caps[1].into(),
                ..Default::default()
            });
        }
    }
    found
}

/// 在表情第一次出现的地方附上说明：:pepe_cry:〔流泪的青蛙〕。
/// 要在外来文字里的〔〕都换掉以后再附，这样群友自己打的说明就冒充不了。
pub fn note_emojis(text: String, emojis: &[CustomEmoji]) -> String {
    let mut notes: Vec<_> = emojis
        .iter()
        .filter(|e| !e.note.is_empty())
        .filter_map(|e| {
            let tag = format!(":{}:", e.name);
            Some((text.find(&tag)? + tag.len(), &e.note))
        })
        .collect();
    if notes.is_empty() {
        return text;
    }
    notes.sort_unstable();
    let mut out = String::with_capacity(text.len() * 2);
    let mut last = 0;
    for (at, note) in notes {
        out.push_str(&text[last..at]);
        out.push('〔');
        out.push_str(note);
        out.push('〕');
        last = at;
    }
    out.push_str(&text[last..]);
    out
}

/// 去掉附在表情后面的说明，只留 :名字:。
pub fn strip_emoji_notes(text: &str) -> Cow<'_, str> {
    if text.contains('〔') {
        NOTE.replace_all(text, "$1")
    } else {
        Cow::Borrowed(text)
    }
}

/// 能不能拿它加反应：普通表情都行，服务器表情要在名单里，别的服务器的 bot 用不了。
pub fn can_react(raw: &str, names: &[String]) -> bool {
    // 普通表情里没有冒号，也没有英文字母。
    if !raw.contains(|c: char| c == ':' || c.is_ascii_alphabetic()) {
        return true;
    }
    let tag = CUSTOM.captures(raw);
    let name = tag.as_ref().map_or(raw, |c| c.get(1).unwrap().as_str());
    let name = name.trim_matches(':');
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// 按服务器给出的顺序建立索引，优先精确命中。同名的、只差大小写的都取最先出现的那个。
pub fn render_custom_emoji(text: &str, lookup: &[(impl AsRef<str>, impl AsRef<str>)]) -> String {
    if lookup.is_empty() || !text.contains(':') {
        return text.to_owned();
    }
    let mut exact = HashMap::new();
    let mut folded = HashMap::new();
    for (name, value) in lookup {
        let (name, value) = (name.as_ref(), value.as_ref());
        exact.entry(name).or_insert(value);
        let key: String = name.chars().default_case_fold().collect();
        folded.entry(key).or_insert(value);
    }

    let render = |part: &str, out: &mut String| {
        let mut last = 0;
        let mut cursor = 0;
        while let Some(caps) = SHORTCODE.captures_at(part, cursor) {
            let matched = caps.get(0).unwrap();
            let prefix = &part[..matched.start()];
            // 跳过现有的 <:名字:id> 和 <a:名字:id>，只跳过冒号，保留相邻匹配的机会。
            if prefix.ends_with('<') || prefix.ends_with("<a") {
                cursor = matched.start() + 1;
                continue;
            }
            let name = &caps[1];
            let replacement = exact.get(name).filter(|s| !s.is_empty()).or_else(|| {
                folded
                    .get(&name.to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
            });
            out.push_str(&part[last..matched.start()]);
            out.push_str(replacement.copied().unwrap_or(matched.as_str()));
            last = matched.end();
            cursor = last;
        }
        out.push_str(&part[last..]);
    };
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for code in CODE_SPAN.find_iter(text) {
        render(&text[last..code.start()], &mut out);
        out.push_str(code.as_str());
        last = code.end();
    }
    render(&text[last..], &mut out);
    out
}
