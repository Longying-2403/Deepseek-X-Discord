use std::collections::HashMap;
use std::sync::LazyLock;

use caseless::Caseless;
use regex::Regex;

// Python 的 \w 对应字母、数字和下划线，不包含组合标记、连接符等。
static CUSTOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<a?:([\pL\pN_]{1,64}):\d{5,25}>").unwrap());
static SHORTCODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":([A-Za-z0-9_]{2,32}):").unwrap());
static CODE_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```|`[^`\n]*`").unwrap());

pub fn clean_custom_emoji(text: &str) -> String {
    CUSTOM.replace_all(text, ":$1:").into_owned()
}

/// 按服务器给出的顺序建立索引，优先精确命中，忽略大小写时取最先出现的名字。
pub fn render_custom_emoji(text: &str, lookup: &[(impl AsRef<str>, impl AsRef<str>)]) -> String {
    if lookup.is_empty() || !text.contains(':') {
        return text.to_owned();
    }
    let mut exact = HashMap::new();
    let mut folded = HashMap::new();
    for (name, value) in lookup {
        let (name, value) = (name.as_ref(), value.as_ref());
        exact.insert(name, value);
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
