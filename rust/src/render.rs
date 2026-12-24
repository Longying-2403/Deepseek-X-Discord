//! 渲染单轮消息、工具结果和历史。只修改明确要求删除、编辑或撤回的部分。

mod history;
mod privacy;
mod review;
mod rewrite;
mod round;
mod tool;

pub use history::*;
pub use privacy::*;
pub use review::*;
pub use rewrite::*;
pub use round::*;
pub use tool::*;

use serde_json::{Value, json};
use std::borrow::Cow;

/// 把文本拆成行，图片块留在原来对应的消息后面。
pub(crate) fn tokens(content: &Value) -> Vec<Value> {
    let lines = |s: &str| s.split('\n').map(Value::from).collect::<Vec<_>>();
    if let Some(text) = content.as_str() {
        return lines(text);
    }
    let mut tokens = Vec::new();
    for part in content.as_array().into_iter().flatten() {
        if part["type"] == "text" {
            tokens.extend(lines(part["text"].as_str().unwrap_or_default()));
        } else {
            tokens.push(part.clone());
        }
    }
    tokens
}

pub(crate) fn untokens(tokens: Vec<Value>) -> Value {
    let mut parts = Vec::new();
    let mut lines = Vec::new();
    for token in tokens {
        if let Value::String(line) = token {
            lines.push(line);
        } else {
            if !lines.is_empty() {
                parts.push(json!({"type":"text", "text":lines.join("\n")}));
                lines.clear();
            }
            parts.push(token);
        }
    }
    if parts.is_empty() {
        return Value::from(lines.join("\n"));
    }
    if !lines.is_empty() {
        parts.push(json!({"type":"text","text":lines.join("\n")}));
    }
    Value::Array(parts)
}

/// 压缩和整理记录时用占位符代替图片，不把 data URI 写进纯文本。
pub fn content_text(content: &Value) -> Cow<'_, str> {
    if let Some(s) = content.as_str() {
        return Cow::Borrowed(s);
    }
    let parts = content.as_array().into_iter().flatten().map(|part| {
        if part["type"] == "text" {
            part["text"].as_str().unwrap_or_default()
        } else {
            "[图片]"
        }
    });
    Cow::Owned(parts.collect::<Vec<_>>().join("\n"))
}

pub fn estimate_tokens(text: &str) -> u64 {
    let mut cjk = 0_u64;
    let mut other = 0_u64;
    for c in text.chars() {
        match c {
            '\u{2e80}'..='\u{9fff}'
            | '\u{ac00}'..='\u{d7af}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff00}'..='\u{ffef}' => cjk += 1,
            _ => other += 1,
        }
    }
    (cjk as f64 * 0.6 + other as f64 * 0.3) as u64 + 4
}

pub fn content_tokens(content: &Value) -> u64 {
    if let Some(s) = content.as_str() {
        return estimate_tokens(s);
    }
    let mut total = 4;
    for part in content.as_array().into_iter().flatten() {
        total += match part["type"].as_str() {
            Some("text") => estimate_tokens(part["text"].as_str().unwrap_or_default()),
            Some("image_url") if part["image_url"]["detail"] == "low" => 200,
            Some("image_url") => 800,
            _ => 0,
        };
    }
    total
}
