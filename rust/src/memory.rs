//! 模型提出的记忆变更。这里只解析意图，权限和数据库写入由引擎处理。

use crate::textutil::is_space;
use serde_json::Value;

#[derive(Clone, PartialEq, Eq)]
pub enum MemoryOp {
    Add {
        text: String,
        sensitive: Option<bool>,
    },
    Edit {
        no: i32,
        text: Option<String>,
        sensitive: Option<bool>,
    },
    Delete(i32),
}

// 消息短编号、队列下标和记忆编号共用取值范围，均不接受布尔值。
pub(crate) fn numeric_id(value: &Value) -> Option<i32> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= i32::MAX as f64).then_some(n as i32)
}

pub(crate) fn digits(text: &str, max_len: usize) -> Option<i32> {
    if text.len() <= max_len && text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

pub fn coerce_no(value: &Value) -> Option<i32> {
    let Some(raw) = value.as_str() else {
        return numeric_id(value);
    };
    let s = raw
        .trim_matches(is_space)
        .trim_matches(['(', ')', '（', '）', '#', '＃']);
    let s = s.strip_prefix('第').unwrap_or(s);
    let s = s.strip_suffix('条').unwrap_or(s);
    digits(s.trim_matches(is_space), 9)
}

/// 没有明确指定敏感性时保留 None，避免把“未指定”当作“可公开”。
pub fn coerce_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(n) => match n.as_i64()? {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        },
        Value::String(s) => match s.trim_matches(is_space).to_lowercase().as_str() {
            "true" | "yes" | "1" | "是" | "对" | "敏感" => Some(true),
            "false" | "no" | "0" | "否" | "不" | "不敏感" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_memory_op(item: &Value) -> Option<MemoryOp> {
    let fields = item.as_object()?;
    let op = item["op"]
        .as_str()
        .unwrap_or_default()
        .trim_matches(is_space)
        .to_lowercase();
    let sensitive = ["sensitive", "private", "secret", "敏感"]
        .iter()
        .find_map(|key| fields.get(*key))
        .and_then(coerce_flag);
    let number = |key: &str| coerce_no(fields.get(key).unwrap_or(&item["no"]));
    if fields.contains_key("add") || op == "add" {
        let text = item["add"]
            .as_str()
            .or_else(|| item["text"].as_str())?
            .trim_matches(is_space);
        return (!text.is_empty()).then(|| MemoryOp::Add {
            text: text.into(),
            sensitive,
        });
    }
    if fields.contains_key("edit") || op == "edit" {
        let no = number("edit")?;
        let text = match &item["text"] {
            Value::String(s) if !s.trim_matches(is_space).is_empty() => {
                Some(s.trim_matches(is_space).into())
            }
            Value::Null if sensitive.is_some() => None,
            _ => return None,
        };
        return Some(MemoryOp::Edit {
            no,
            text,
            sensitive,
        });
    }
    for key in ["delete", "remove"] {
        if fields.contains_key(key) || op == key {
            return number(key).map(MemoryOp::Delete);
        }
    }
    None
}
