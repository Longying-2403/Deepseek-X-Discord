//! 命令输入和 config.toml 的 [defaults] 共用这组解析规则。

use super::{Kind, Spec};
use crate::textutil::{is_space, normalize_number};
use serde_json::{Value, json};

pub const RESET_WORDS: &[&str] = &["默认", "default", "reset", "清除"];

pub const PRESETS: &[(&str, usize, bool)] =
    &[("安静", 10, false), ("普通", 5, true), ("话痨", 3, true)];

pub fn check_range(minutes: usize) -> (usize, usize) {
    (minutes, minutes.saturating_add(minutes.div_ceil(2).max(1)))
}

/// 安静时间下限、上限（小时）及当天发言次数下限、上限。
pub type Interval = (f64, f64, usize, usize);

pub const BUBBLE_LEVELS: &[(&str, Interval)] = &[
    ("low", (8., 12., 1, 1)),
    ("mid", (4., 6., 3, 3)),
    ("high", (2., 3., 5, 5)),
];

pub const REACH_LEVELS: &[(&str, Interval)] = &[
    ("low", (6., 10., 1, 2)),
    ("mid", (3., 5., 3, 4)),
    ("high", (1.5, 3., 5, 7)),
];

pub const LEVEL_LABELS: &[(&str, &str)] =
    &[("off", "关"), ("low", "低"), ("mid", "中"), ("high", "高")];

pub fn level_name(level: &str) -> &str {
    (LEVEL_LABELS.iter())
        .find(|(code, _)| *code == level)
        .map_or(level, |(_, name)| name)
}

fn text(raw: &Value) -> String {
    match raw {
        Value::String(s) => s.trim_matches(is_space).to_owned(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        _ => raw.to_string(),
    }
}

pub(super) fn switch(raw: &Value) -> Option<bool> {
    match text(raw).to_lowercase().as_str() {
        "on" | "true" | "1" | "yes" | "y" | "开" | "是" | "启用" | "打开" => Some(true),
        "off" | "false" | "0" | "no" | "n" | "关" | "否" | "停用" | "关闭" => Some(false),
        _ => None,
    }
}

pub fn level_of(raw: &Value) -> Result<&'static str, &'static str> {
    match text(raw).to_lowercase().as_str() {
        "low" | "低" => Ok("low"),
        "mid" | "中" | "medium" | "middle" => Ok("mid"),
        "high" | "高" => Ok("high"),
        _ => match switch(raw) {
            Some(true) => Ok("mid"),
            Some(false) => Ok("off"),
            None => Err("只能是：关 / 低 / 中 / 高"),
        },
    }
}

pub fn parse_value(spec: &Spec, raw: &Value) -> Result<Value, String> {
    let error = |msg: &str| format!("「{}」{msg}", spec.label);
    let number = || normalize_number(&text(raw))?.parse::<f64>().ok();
    let range = |v: f64, min: f64, max: f64| {
        if v < min {
            Err(error(&format!("不能小于 {min}")))
        } else if v > max {
            Err(error(&format!("不能大于 {max}")))
        } else {
            Ok(())
        }
    };
    match spec.kind {
        _ if spec.key == "bubble" => level_of(raw).map(Value::from).map_err(error),
        Kind::Bool(_) => switch(raw)
            .map(Value::from)
            .ok_or_else(|| error("只能填 开/关")),
        Kind::Int(_, min, max) => {
            // 保持既有命令行为，先朝零取整再判断范围。
            let v = number()
                .filter(|n| n.is_finite())
                .ok_or_else(|| error("要填整数"))?
                .trunc();
            range(v, min as f64, max as f64)?;
            Ok(json!(v as i64))
        }
        Kind::Float(_, min, max) => {
            let v = number().ok_or_else(|| error("要填数字"))?;
            if !v.is_finite() {
                return Err(error("要填正常的数字"));
            }
            range(v, min, max)?;
            Ok(json!(v))
        }
        Kind::Text(_, choices) => {
            let mut v = text(raw);
            if !choices.is_empty() {
                v.make_ascii_lowercase();
                if !choices.contains(&v.as_str()) {
                    return Err(error(&format!("只能是：{}", choices.join(" / "))));
                }
            }
            Ok(Value::String(v))
        }
    }
}

// 和 Python 的 :g 写法一样。默认六位有效数字，指数较大或较小时用科学计数法。
fn display_number(value: f64) -> String {
    let scientific = format!("{value:.5e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exp = exponent.parse::<i32>().expect("浮点数的十进制指数");
    if !(-4..6).contains(&exp) {
        return format!(
            "{}e{exp:+03}",
            mantissa.trim_end_matches('0').trim_end_matches('.')
        );
    }
    let digits = (5 - exp) as usize;
    let fixed = format!("{value:.digits$}");
    if digits == 0 {
        fixed
    } else {
        fixed.trim_end_matches('0').trim_end_matches('.').into()
    }
}

pub fn format_value(spec: &Spec, value: &Value) -> String {
    // 分几档的写成按钮上的字。
    if matches!(spec.kind, Kind::Text(_, codes) if !codes.is_empty()) {
        return level_name(level_of(value).unwrap_or("off")).into();
    }
    if spec.key == "persona" {
        return match value.as_str() {
            Some(s) if !s.is_empty() => format!("{} 字的自定义人设", s.chars().count()),
            _ => "（默认人设）".into(),
        };
    }
    match spec.kind {
        Kind::Bool(_) => if value == true { "开" } else { "关" }.into(),
        Kind::Float(..) => value.as_f64().map_or_else(|| text(value), display_number),
        _ if value == "" => "（无）".into(),
        _ => text(value),
    }
}
