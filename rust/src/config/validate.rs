//! 静态配置在反序列化前按字段检查。只报告键名和规则，不把原值送入日志。
use serde_json::{Value, json};

// 兼容旧配置的整数字符串。不得把小数、NaN 或过大的数截成有效钟点。
fn hour(raw: &Value) -> Option<u8> {
    let n = if let Some(s) = raw.as_str() {
        s.trim().parse::<u8>().ok()?
    } else {
        let number = raw.as_f64()?;
        if !(0.0..=24.).contains(&number) || number.fract() != 0. {
            return None;
        }
        number as u8
    };
    (n <= 24).then_some(n)
}

fn peak_hours(raw: &mut Value) -> bool {
    let Some(pairs) = raw.as_array_mut() else {
        return false;
    };
    pairs.len() <= 24
        && pairs.iter_mut().all(|pair| {
            let Some(hours) = pair.as_array().filter(|v| v.len() == 2) else {
                return false;
            };
            let (Some(start), Some(end)) = (hour(&hours[0]), hour(&hours[1])) else {
                return false;
            };
            *pair = json!([start, end]);
            start < end
        })
}

pub(super) fn field(
    section: &str,
    key: &str,
    default: &Value,
    raw: &mut Value,
) -> Result<(), String> {
    let invalid = || format!("config.toml 里 [{section}] {key} 类型或范围不正确");
    let ok = if default.is_f64() {
        let n = raw.as_f64().filter(|v| v.is_finite()).ok_or_else(invalid)?;
        match key {
            "file_timeout_seconds" | "timeout_seconds" | "tick_seconds" => {
                (1e-9..=3600.).contains(&n)
            }
            "typing_chars_per_second" => n > 0. && n <= 1_000_000.,
            "typing_min_seconds" | "typing_max_seconds" => (0.0..=3600.).contains(&n),
            "bubble_greet_share" | "reach_search_share" | "bubble_x_share" | "offpeak_factor" => {
                (0.0..=1.).contains(&n)
            }
            "share_recent_hours" | "remind_late_hours" => (0.0..=366. * 24.).contains(&n),
            "hard_stop_multiplier" => (0.0..=1_000.).contains(&n),
            _ if section == "pricing" => (0.0..=1_000_000.).contains(&n),
            // 消息积压、整理、合并和冷却均以秒为单位，零值表示不等待。
            _ => (0.0..=366. * 86400.).contains(&n),
        }
    } else if default.is_u64() {
        let n = raw.as_u64().ok_or_else(invalid)?;
        match key {
            "desktop_port" => n <= u16::MAX as u64,
            "max_retries" => n <= 10,
            "bubble_from_hour" => n < 24,
            "bubble_until_hour" => n <= 24,
            "file_max_bytes" => n <= 100 * 1024 * 1024,
            "image_max_bytes" => n <= crate::files::MAX_RAW_BYTES as u64,
            "image_max_side" | "low_detail_max_side" => (1..=8192).contains(&n),
            "max_pending_messages" | "max_batch_messages" => (1..=10_000).contains(&n),
            "max_output_tokens" | "max_thinking_tokens" => (1..=1_000_000).contains(&n),
            "max_searches_per_round"
            | "max_links_per_round"
            | "max_files_per_round"
            | "max_images_per_round"
            | "image_candidates"
            | "remind_max_targets" => n <= 100,
            // 其余文本长度和条数也要有上限，避免用户配置直接控制极大的分配和乘法。
            _ => n <= 1_000_000,
        }
    } else if key == "peak_hours_utc" {
        peak_hours(raw)
    } else if key == "timezone" {
        raw.as_str()
            .is_some_and(|tz| tz.parse::<chrono_tz::Tz>().is_ok())
    } else if default.is_boolean() {
        let on = super::values::switch(raw);
        if let Some(on) = on {
            *raw = json!(on);
        }
        on.is_some()
    } else {
        raw.is_string()
    };
    ok.then_some(()).ok_or_else(invalid)
}
