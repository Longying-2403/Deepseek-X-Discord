//! Discord 的原始事件 / REST Message 到引擎消息。该阶段不发网络请求。
mod guild;
mod media;

pub use guild::{
    assets, channel_info, emoji_lookup, place, reacted_with, reaction, resolve_reaction, sticker_id,
};
pub(in crate::discord) use media::original_name;

use super::id;
use crate::{
    models::IncomingMessage,
    net::HttpClient,
    textutil::{clean_custom_emoji, custom_emojis, is_space},
};
use regex::{Captures, Regex};
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

pub struct Context<'a> {
    pub bot_id: u64,
    /// 仅在私信已核对归属和成员资格后填写。
    pub dm_guild: Option<u64>,
    /// 仅帖子带这个值，普通文字频道所在的类别放在 category。
    pub parent: Option<u64>,
    pub category: Option<u64>,
    pub aliases: &'a [String],
    pub own_ids: &'a HashSet<u64>,
    pub http: &'a HttpClient,
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn number(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok(),
        _ => v.as_u64(),
    }
}

fn find(items: &[Value], key: u64) -> Option<&Value> {
    items.iter().find(|item| id(&item["id"]) == Some(key))
}

fn name(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

pub(super) fn display<'a>(user: &'a Value, member: &'a Value) -> &'a str {
    [
        &member["nick"],
        &user["member"]["nick"],
        &user["global_name"],
        &user["username"],
    ]
    .into_iter()
    .find_map(name)
    .unwrap_or("未知用户")
}

pub fn aliases(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(|s| s.trim_matches(is_space))
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn called(text: &str, aliases: &[String]) -> bool {
    if aliases.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    aliases.iter().filter(|a| !a.is_empty()).any(|a| {
        if !a.is_ascii() {
            return lower.contains(a);
        }
        lower.match_indices(a).any(|(i, _)| {
            !lower.as_bytes()[..i].last().is_some_and(word)
                && !lower.as_bytes().get(i + a.len()).is_some_and(word)
        })
    })
}

// Discord 网关发送原始 <@id> 等标记，接入层使用与 discord.py clean_content 相同的显示名。
fn content(data: &Value, guild: &Value) -> String {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<(@[!&]?|#)([0-9]{1,20})>").unwrap());
    static PING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"@(everyone|here|[!&]?[0-9]{17,20})").unwrap());
    let text = data["content"].as_str().unwrap_or_default();
    let expanded = TAG.replace_all(text, |cap: &Captures<'_>| {
        let Ok(key) = cap[2].parse::<u64>() else {
            return cap[0].to_owned();
        };
        match &cap[1] {
            "#" => {
                let ch = find(items(&guild["channels"]), key)
                    .or_else(|| find(items(&guild["threads"]), key));
                format!(
                    "#{}",
                    ch.and_then(|c| name(&c["name"]))
                        .unwrap_or("deleted-channel")
                )
            }
            "@&" => format!(
                "@{}",
                find(items(&guild["roles"]), key)
                    .and_then(|r| name(&r["name"]))
                    .unwrap_or("deleted-role")
            ),
            _ => {
                let member = guild::member(guild, key);
                let user =
                    find(items(&data["mentions"]), key).or_else(|| member.map(|m| &m["user"]));
                format!(
                    "@{}",
                    user.map_or("deleted-user", |u| display(
                        u,
                        member.unwrap_or(&Value::Null)
                    ))
                )
            }
        }
    });
    PING.replace_all(&expanded, "@\u{200b}$1").into_owned()
}

fn role_call(data: &Value, guild: &Value, bot: u64) -> bool {
    items(&data["mention_roles"])
        .iter()
        .filter_map(id)
        .any(|role| {
            find(items(&guild["roles"]), role)
                .is_some_and(|r| id(&r["tags"]["bot_id"]) == Some(bot))
        })
}

/// 只依赖事件本身。服务器消息优先使用 convert_in_guild 以解析身份组和频道名。
pub fn convert(data: &Value, ctx: &Context<'_>) -> Option<IncomingMessage> {
    convert_in_guild(data, ctx, &Value::Null)
}

/// guild 传 GUILD_CREATE 对象。REST 获取的消息可能不带 guild_id，此时只接受调用方传入的已核对服务器。
pub fn convert_in_guild(data: &Value, ctx: &Context<'_>, guild: &Value) -> Option<IncomingMessage> {
    if !matches!(data.get("type").map(number), None | Some(Some(0 | 19))) {
        return None;
    }
    let user = &data["author"];
    let author_id = id(&user["id"])?;
    let is_bot = user["bot"] == true || !data["webhook_id"].is_null();
    let private = ctx.dm_guild.is_some();
    if author_id == ctx.bot_id || private && is_bot {
        return None;
    }
    let cached = id(&guild["id"]);
    let guild_id = match (ctx.dm_guild, data.get("guild_id").filter(|g| !g.is_null())) {
        (Some(_), Some(_)) => return None,
        (Some(gid), None) if gid != 0 => gid,
        (None, Some(gid)) => id(gid)?,
        (None, None) => cached?,
        _ => return None,
    };
    if cached.is_some_and(|gid| gid != guild_id) {
        return None;
    }

    let channel_id = id(&data["channel_id"])?;
    // 私信昵称取对方当前私信显示名，不能通过私信里的原始标记展开所绑定服务器的成员、身份组或频道。
    let room = if private { &Value::Null } else { guild };
    let raw = content(data, room);
    let mut text = clean_custom_emoji(&raw);
    let mentions = items(&data["mentions"]);
    let mentions_bot = private
        || mentions.iter().any(|u| id(&u["id"]) == Some(ctx.bot_id))
        || role_call(data, room, ctx.bot_id)
        || called(&text, ctx.aliases);
    let mentioned = mentions
        .iter()
        .filter_map(|u| {
            let uid = id(&u["id"])?;
            (uid != ctx.bot_id && u["bot"] != true).then(|| {
                let m = guild::member(room, uid).unwrap_or(&Value::Null);
                (uid, display(u, m).to_owned())
            })
        })
        .collect();

    let reference = &data["message_reference"];
    let forwarded = number(&reference["type"]) == Some(1);
    let mut inner = String::new();
    let mut emojis = custom_emojis(&raw);
    if forwarded {
        let snapshot = &data["message_snapshots"][0];
        let shared = snapshot["message"]["content"]
            .as_str()
            .or_else(|| snapshot["content"].as_str())
            .unwrap_or_default();
        emojis = custom_emojis(&format!("{raw}\n{shared}"));
        inner = clean_custom_emoji(shared);
        if !text.is_empty() {
            text.push('\n');
        }
        text = format!("{text}[转发] {inner}")
            .trim_matches(is_space)
            .to_owned();
    }
    let reply_to_id = if !forwarded && id(&reference["channel_id"]) == Some(channel_id) {
        id(&reference["message_id"])
    } else {
        None
    };
    let reply_to_bot = reply_to_id.is_some_and(|mid| {
        id(&data["referenced_message"]["author"]["id"])
            .map_or_else(|| ctx.own_ids.contains(&mid), |uid| uid == ctx.bot_id)
    });

    let mut message = IncomingMessage {
        authored_text: Some(data["content"].as_str().unwrap_or_default().to_owned()),
        attachment_ids: items(&data["attachments"])
            .iter()
            .map(|a| id(&a["id"]))
            .collect(),
        message_id: id(&data["id"])?,
        channel_id,
        guild_id,
        author_id,
        author_name: display(user, &data["member"]).to_owned(),
        text,
        emojis,
        is_bot,
        private,
        reply_to_id,
        reply_to_bot,
        mentions_bot,
        mentioned,
        parent_id: ctx.parent.filter(|_| !private),
        category_id: ctx.category.filter(|_| !private),
        links_parsed: true,
        ..Default::default()
    };
    media::append(&mut message, data, &raw, &inner, ctx.http);
    Some(message)
}
