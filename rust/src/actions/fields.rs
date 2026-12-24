//! 模型常把编号、名称或查询词写成几种不同的格式。

use crate::{
    memory::{digits, numeric_id},
    models::truthy,
    textutil::is_space,
};
use serde_json::Value;

pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

pub(super) fn take(s: &str, limit: usize) -> &str {
    match s.char_indices().nth(limit) {
        Some((end, _)) => &s[..end],
        None => s,
    }
}

pub(super) fn single_line(s: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut gap = false;
    let mut left = limit;
    for c in s.chars() {
        if is_space(c) {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(' ');
            left -= 1;
            gap = false;
        }
        if left == 0 {
            break;
        }
        out.push(c);
        left -= 1;
        if left == 0 {
            break;
        }
    }
    out
}

/// Python 的 dict.get(key, fallback) 只有键缺失时才使用备用字段。
pub(super) fn first<'a>(item: &'a Value, names: &[&str]) -> &'a Value {
    names
        .iter()
        .find_map(|name| item.get(*name))
        .unwrap_or(&Value::Null)
}

pub(super) fn non_null<'a>(item: &'a Value, names: &[&str]) -> &'a Value {
    names
        .iter()
        .map(|name| &item[*name])
        .find(|v| !v.is_null())
        .unwrap_or(&Value::Null)
}

pub(super) fn list(v: &Value) -> &[Value] {
    v.as_array()
        .map_or_else(|| std::slice::from_ref(v), Vec::as_slice)
}

pub(super) fn number(value: &Value) -> Option<i32> {
    match value.as_str() {
        Some(s) => digits(trim(s).trim_start_matches('#'), 18),
        None => numeric_id(value),
    }
}

pub(super) fn image_number(value: &Value) -> Option<i32> {
    let Some(s) = value.as_str() else {
        return numeric_id(value);
    };
    let s = trim(s);
    let s = s.strip_prefix('图').unwrap_or(s);
    let s = s.strip_prefix('第').unwrap_or(s);
    let s = s.strip_suffix('张').unwrap_or(s);
    digits(trim(s).trim_start_matches('#'), 18)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if n.is_f64() => Some(super::history::float_text(n.as_f64()?)),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.into()),
        _ => None,
    }
}

pub(super) fn word(v: &Value) -> String {
    if !truthy(v) {
        return String::new();
    }
    // 避免把写成对象或数组的操作名当作省略，触发默认行为。
    scalar(v).map_or_else(|| "?".into(), |s| trim(&s).to_lowercase())
}

pub(super) fn affirmative(v: &Value) -> bool {
    matches!(word(v).as_str(), "true" | "yes" | "1" | "是" | "对")
}

pub(super) fn text_field(item: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|key| {
        let v = &item[*key];
        let raw = match v {
            Value::Array(values) => values
                .iter()
                .filter_map(scalar)
                .collect::<Vec<_>>()
                .join(" "),
            Value::Bool(_) => return None,
            _ => scalar(v)?,
        };
        let text = single_line(&raw, super::MAX_QUERY_CHARS);
        (!text.is_empty()).then_some(text)
    })
}
