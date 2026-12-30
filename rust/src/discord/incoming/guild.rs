//! 仅根据已缓存的 Discord 服务器对象生成频道信息、表情和可见范围。
use super::{display, find, id, items, name, number};
use crate::{
    discord::delivery::Assets,
    models::{ChannelInfo, ChannelPlace, CustomEmoji},
    render::neutralize,
    textutil::one_line,
};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

const VIEW_CHANNEL: u64 = 1 << 10;
const ADMINISTRATOR: u64 = 1 << 3;

pub(super) fn member(guild: &Value, uid: u64) -> Option<&Value> {
    items(&guild["members"])
        .iter()
        .find(|m| id(&m["user"]["id"]) == Some(uid))
}

/// 使用 @everyone 的基础权限和频道覆盖。缺失必要缓存时不把内容共享到其他频道。
fn visible(guild: &Value, ch: &Value) -> Option<bool> {
    let gid = id(&guild["id"])?;
    let role = find(items(&guild["roles"]), gid)?;
    let mut bits = number(&role["permissions"])?;
    if bits & ADMINISTRATOR != 0 {
        return Some(true);
    }
    for rule in ch["permission_overwrites"].as_array()? {
        if id(&rule["id"])? == gid && number(&rule["type"])? == 0 {
            bits = (bits & !number(&rule["deny"])?) | number(&rule["allow"])?;
        }
    }
    Some(bits & VIEW_CHANNEL != 0)
}

pub fn place(guild: &Value, channel: &Value) -> Option<ChannelPlace> {
    let guild_id = id(&guild["id"])?;
    let cid = id(&channel["id"])?;
    if !channel["guild_id"].is_null() && id(&channel["guild_id"]) != Some(guild_id) {
        return None;
    }
    let kind = number(&channel["type"]);
    if kind == Some(1) {
        return Some(ChannelPlace {
            guild_id,
            name: "私信".into(),
            dm: true,
            ..Default::default()
        });
    }
    if kind == Some(3) {
        return None;
    }
    let thread = matches!(kind, Some(10..=12));
    let private_thread = kind == Some(12);
    let parent = id(&channel["parent_id"]);
    let source = if thread {
        parent.and_then(|key| find(items(&guild["channels"]), key))
    } else {
        Some(channel)
    };
    let public = !private_thread
        && channel["nsfw"] != true
        && guild["unavailable"] != true
        && source.is_some_and(|c| {
            matches!(number(&c["type"]), Some(0 | 2 | 5 | 13 | 15 | 16))
                && c["nsfw"] != true
                && visible(guild, c) == Some(true)
        });
    Some(ChannelPlace {
        guild_id,
        name: name(&channel["name"]).map_or_else(|| cid.to_string(), str::to_owned),
        parent_id: parent.filter(|_| thread),
        category_id: source.and_then(|c| id(&c["parent_id"])),
        public,
        private_thread,
        dm: false,
    })
}

fn usable(v: &Value) -> Option<(&str, u64)> {
    if v["available"] == false {
        return None;
    }
    Some((name(&v["name"])?, id(&v["id"])?))
}

/// 保留服务器原有顺序以便同名表情取第一个。私信可以用绑定服务器的表情，但不能发该服的贴图。
pub fn assets(guild: &Value, bot_id: u64, private: bool) -> Assets {
    let mut roles: HashSet<_> = member(guild, bot_id)
        .into_iter()
        .flat_map(|m| items(&m["roles"]))
        .filter_map(id)
        .collect();
    roles.extend(id(&guild["id"]));
    let mut out = Assets::default();
    for e in items(&guild["emojis"]) {
        let Some((name, eid)) = usable(e) else {
            continue;
        };
        if let Some(required) = e.get("roles")
            && !required.as_array().is_some_and(|list| {
                list.is_empty() || list.iter().filter_map(id).any(|k| roles.contains(&k))
            })
        {
            continue;
        }
        let tag = if e["animated"] == true { "a" } else { "" };
        out.emojis
            .push((name.to_owned(), format!("<{tag}:{name}:{eid}>")));
    }
    if !private {
        out.stickers = items(&guild["stickers"])
            .iter()
            .filter_map(usable)
            .map(|(s, k)| (s.to_owned(), k))
            .collect();
    }
    out
}

pub fn emoji_lookup(guild: &Value, bot_id: u64) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for (name, code) in assets(guild, bot_id, true).emojis {
        result.entry(name).or_insert(code);
    }
    result
}

pub fn sticker_id(name: &str, guild: &Value) -> Option<u64> {
    items(&guild["stickers"])
        .iter()
        .filter_map(usable)
        .find_map(|(s, k)| s.eq_ignore_ascii_case(name.trim()).then_some(k))
}

/// 返回 Discord REST 的 name:id 或原样 Unicode，URL 编码由发送层统一执行。
pub fn resolve_reaction(raw: &str, emojis: &[(String, String)]) -> String {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^<a?:([\pL\pN_]+):([0-9]+)>$").unwrap());
    let text = raw.trim();
    let tag = TAG.captures(text);
    let wanted = tag
        .as_ref()
        .map_or_else(|| text.trim_matches(':'), |c| c.get(1).unwrap().as_str());
    let wanted_id = tag.as_ref().and_then(|c| c[2].parse::<u64>().ok());
    let mut by_name = None;
    let mut folded = None;
    for (name, code) in emojis {
        let Some(caps) = TAG.captures(code) else {
            continue;
        };
        let Ok(key) = caps[2].parse::<u64>() else {
            continue;
        };
        let form = || format!("{name}:{key}");
        if wanted_id == Some(key) {
            return form();
        }
        if name == wanted {
            by_name.get_or_insert_with(form);
        } else if name.eq_ignore_ascii_case(wanted) {
            folded.get_or_insert_with(form);
        }
    }
    by_name.or(folded).unwrap_or_else(|| text.to_owned())
}

/// 反应事件里的表情。普通表情的名字就是它自己，服务器表情另有 ID。
pub fn reacted_with(emoji: &Value) -> Option<CustomEmoji> {
    Some(CustomEmoji {
        id: id(&emoji["id"]).unwrap_or(0),
        name: neutralize(&one_line(name(&emoji["name"])?, 32)),
        ..Default::default()
    })
}

pub fn reaction(raw: &str, guild: &Value, bot_id: u64) -> String {
    resolve_reaction(raw, &assets(guild, bot_id, true).emojis)
}

pub fn channel_info(
    guild: &Value,
    channel: &Value,
    bot: &Value,
    dm_user: Option<&Value>,
) -> ChannelInfo {
    let private = dm_user.is_some();
    let bot_id = id(&bot["id"]).unwrap_or_default();
    let bot_name = display(bot, member(guild, bot_id).unwrap_or(&Value::Null));
    let channel_name = if private {
        "私信".into()
    } else {
        name(&channel["name"]).map_or_else(
            || id(&channel["id"]).map_or(String::new(), |cid| cid.to_string()),
            str::to_owned,
        )
    };
    let available = assets(guild, bot_id, private);
    let mut emojis: Vec<(String, u64)> = available
        .emojis
        .into_iter()
        .filter_map(|(name, tag)| {
            let key = tag.strip_suffix('>')?.rsplit(':').next()?.parse().ok()?;
            Some((name, key))
        })
        .collect();
    let mut stickers: Vec<_> = available
        .stickers
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    // 同名的留服务器里排在前面的那个，和发出去时认的一样。
    emojis.sort_by(|a, b| a.0.cmp(&b.0));
    emojis.dedup_by(|b, a| a.0 == b.0);
    let (emojis, emoji_ids) = emojis.into_iter().unzip();
    stickers.sort_unstable();
    stickers.dedup();
    let dm_with = dm_user.map(|user| {
        let m = id(&user["id"])
            .and_then(|uid| member(guild, uid))
            .unwrap_or(&Value::Null);
        display(user, m).to_owned()
    });
    ChannelInfo {
        guild_name: name(&guild["name"]).unwrap_or("未知服务器").to_owned(),
        channel_name,
        bot_name: bot_name.to_owned(),
        emojis,
        emoji_ids,
        stickers,
        dm_with,
        dm_user: dm_user.and_then(|u| id(&u["id"])),
    }
}
