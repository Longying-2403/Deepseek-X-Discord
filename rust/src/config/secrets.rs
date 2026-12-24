//! 环境变量中的凭据单独保存，不派生 Debug 和 Serialize。

use crate::textutil::{is_space, normalize_number};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

pub struct Secrets {
    pub discord_token: String,
    pub deepseek_api_key: String,
    pub owner_id: u64,
    pub control_guild_ids: Vec<u64>,
    pub discord_proxy: Option<String>,
    pub tavily_api_key: Option<String>,
    pub desktop_token: Option<String>,
}

const INVALID_IDS: &str =
    "OWNER_ID / CONTROL_GUILD_ID 必须是纯数字 ID（CONTROL_GUILD_ID 可以填几个，用逗号隔开）";

pub fn parse_guild_ids(raw: &str) -> Result<Vec<u64>, String> {
    let normalized: String = raw.nfkc().collect();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for part in normalized
        .split(|c| is_space(c) || matches!(c, ',' | '、' | ';'))
        .filter(|s| !s.is_empty())
    {
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return Err(INVALID_IDS.into());
        }
        let id = part.parse::<u64>().map_err(|_| INVALID_IDS.to_owned())?;
        if id > 0 && seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// 传入显式映射时绝不回退读取进程环境，测试可完全隔离。
pub fn load_secrets(env: Option<&HashMap<String, String>>) -> Result<Secrets, String> {
    let get = |key: &str| {
        let value = match env {
            Some(env) => env.get(key).cloned(),
            None => std::env::var(key).ok(),
        }?;
        let value = value.trim_matches(is_space);
        (!value.is_empty()).then(|| value.to_owned())
    };
    let required = ["DISCORD_TOKEN", "DEEPSEEK_API_KEY", "OWNER_ID"];
    let values = required.map(get);
    let missing: Vec<_> = required
        .iter()
        .zip(&values)
        .filter_map(|(&key, value)| value.is_none().then_some(key))
        .collect();
    let [Some(discord_token), Some(deepseek_api_key), Some(owner)] = values else {
        return Err(format!(
            "缺少环境变量：{}（请按 .env.example 填好 .env）",
            missing.join("、")
        ));
    };
    let owner_id = normalize_number(&owner)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| INVALID_IDS.to_owned())?;
    Ok(Secrets {
        discord_token,
        deepseek_api_key,
        owner_id,
        control_guild_ids: parse_guild_ids(&get("CONTROL_GUILD_ID").unwrap_or_default())?,
        discord_proxy: get("DISCORD_PROXY"),
        tavily_api_key: get("TAVILY_API_KEY"),
        desktop_token: get("DESKTOP_TOKEN"),
    })
}
