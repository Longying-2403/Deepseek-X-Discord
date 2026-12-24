//! 读取静态 TOML 配置和运行时设置的默认值。凭据单独读取，配置文件不携带密钥。

mod secrets;
mod sections;
mod specs;
mod validate;
mod values;

pub use secrets::{Secrets, load_secrets, parse_guild_ids};
pub use sections::{BotConfig, DeepSeekConfig, EngineConfig};
pub use specs::{Kind, Level, SPECS, Spec, builtin_defaults, keys, spec};
pub use values::{
    BUBBLE_LEVELS, Interval, LEVEL_LABELS, PRESETS, REACH_LEVELS, RESET_WORDS, check_range,
    format_value, level_of, parse_value,
};

use crate::pricing::Pricing;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::path::Path;

#[derive(Clone, Serialize)]
pub struct AppConfig {
    pub deepseek: DeepSeekConfig,
    pub pricing: Pricing,
    pub bot: BotConfig,
    pub engine: EngineConfig,
    pub defaults: Map<String, Value>,
    pub unknown: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            deepseek: DeepSeekConfig::default(),
            bot: BotConfig::default(),
            pricing: Pricing::default(),
            engine: EngineConfig::default(),
            defaults: builtin_defaults(),
            unknown: Vec::new(),
        }
    }
}

fn retired(section: &str, key: &str) -> bool {
    matches!(
        (section, key),
        (
            "deepseek",
            "search_base_url" | "search_timeout_seconds" | "search_max_uses"
        ) | ("engine", "react_cost" | "bubble_daily_limit")
            | (
                "defaults",
                "refill_turns"
                    | "quota_capacity"
                    | "min_speak_gap"
                    | "min_eval_interval"
                    | "bubble_hours"
            )
    )
}

fn section<'a>(data: &'a toml::Table, name: &str) -> Result<Option<&'a toml::Table>, String> {
    data.get(name)
        .map(|value| {
            value
                .as_table()
                .ok_or_else(|| format!("config.toml 里 [{name}] 必须是表"))
        })
        .transpose()
}

// serde_json 的浮点数不能表示 NaN 和无穷，交给与命令输入相同的校验逻辑报错。
fn raw_value(raw: &toml::Value) -> Value {
    match raw {
        toml::Value::Float(v) if !v.is_finite() => Value::String(v.to_string()),
        _ => json!(raw),
    }
}

fn fill<T: Default + Serialize + DeserializeOwned>(
    data: &toml::Table,
    name: &str,
    unknown: &mut Vec<String>,
) -> Result<T, String> {
    let Some(table) = section(data, name)? else {
        return Ok(T::default());
    };
    let mut fields = json!(T::default());
    for (key, value) in table {
        if retired(name, key) {
            continue;
        }
        if fields.get(key).is_none() {
            unknown.push(format!("[{name}] {key}"));
            continue;
        }
        // 静态字段按声明的类型校验。NaN/Inf 保持为 JSON null，不能混进字符串字段。
        let mut raw = json!(value);
        if name == "bot" && key == "shared_cards" {
            // 这一项涉及并卡，不能把写错的字符串视作开关已打开。
            let enabled = values::switch(&raw)
                .ok_or("config.toml 里 [bot] shared_cards 只能填 true 或 false")?;
            raw = json!(enabled);
        }
        validate::field(name, key, &fields[key], &mut raw)?;
        fields[key] = raw;
    }
    serde_json::from_value(fields).map_err(|_| format!("config.toml 里 [{name}] 的配置类型不正确"))
}

impl AppConfig {
    pub fn from_toml(input: &str) -> Result<Self, String> {
        let data: toml::Table = toml::from_str(input).map_err(|e: toml::de::Error| {
            // 语法错误只报告位置，避免把配置中的人设等原文打印到日志。
            let line = e
                .span()
                .map(|s| 1 + input.bytes().take(s.start).filter(|&b| b == b'\n').count())
                .unwrap_or(1);
            format!("config.toml 第 {line} 行附近的 TOML 语法有误")
        })?;
        let mut unknown = Vec::new();
        let deepseek = fill(&data, "deepseek", &mut unknown)?;
        let bot = fill(&data, "bot", &mut unknown)?;
        let engine: EngineConfig = fill(&data, "engine", &mut unknown)?;
        if engine.typing_min_seconds > engine.typing_max_seconds {
            return Err(
                "config.toml 里 [engine] typing_min_seconds 不能大于 typing_max_seconds".into(),
            );
        }
        let pricing = fill(&data, "pricing", &mut unknown)?;
        let mut defaults = builtin_defaults();
        if let Some(table) = section(&data, "defaults")? {
            for (key, raw) in table {
                if retired("defaults", key) {
                    continue;
                }
                if let Some(definition) = spec(key) {
                    defaults.insert(key.clone(), parse_value(definition, &raw_value(raw))?);
                } else {
                    unknown.push(format!("[defaults] {key}"));
                }
            }
        }
        for key in data.keys() {
            if !matches!(
                key.as_str(),
                "deepseek" | "bot" | "engine" | "pricing" | "defaults"
            ) {
                unknown.push(format!("[{key}]"));
            }
        }
        Ok(Self {
            deepseek,
            bot,
            engine,
            pricing,
            defaults,
            unknown,
        })
    }
}

pub fn load_config(path: Option<&Path>) -> Result<AppConfig, String> {
    let Some(path) = path else {
        return Ok(AppConfig::default());
    };
    match std::fs::read_to_string(path) {
        Ok(input) => AppConfig::from_toml(&input),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(AppConfig::default()),
        Err(error) => Err(format!("无法读取 {}：{error}", path.display())),
    }
}

pub fn unknown_note(cfg: &AppConfig) -> Option<String> {
    (!cfg.unknown.is_empty()).then(|| format!(
        "config.toml 里有不认识的配置项，已跳过：{}（拼错了？或者 config.toml 比代码新：换了新版要重新构建）",
        cfg.unknown.join("、")
    ))
}
