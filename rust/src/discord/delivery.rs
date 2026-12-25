//! 把已通过引擎权限检查的动作转换成 Discord 请求。异步操作不持有引擎或 SQLite。
use super::{
    incoming::resolve_reaction,
    rest::{Api, DiscordError, Submission},
};
use crate::{
    engine::{
        Outgoing,
        reminders::{Destination, Dispatch, Outcome, button_id},
    },
    textutil::{DISCORD_LIMIT, render_custom_emoji},
};
use serde_json::{Value, json};

const SUPPRESS_EMBEDS: u32 = 4;
const EPHEMERAL: u32 = 64;

#[derive(Default, Clone)]
pub struct Assets {
    /// 已过滤当前 Bot 角色不可用的表情，值为 <:名称:id> 或 <a:名称:id>。
    pub emojis: Vec<(String, String)>,
    pub stickers: Vec<(String, u64)>,
}

/// 不从正文解析用户、身份组或全体提及。可提醒的用户编号只能由调用方明确指定。
pub fn allowed_mentions(ping: bool, mentions: &[u64]) -> Value {
    let mut users = Vec::new();
    for id in mentions {
        if *id != 0 && !users.contains(id) {
            users.push(*id);
            if users.len() == 100 {
                break;
            }
        }
    }
    json!({"parse":[],"users":users.into_iter().map(|n|n.to_string()).collect::<Vec<_>>(),"roles":[],"replied_user":ping})
}

fn base(channel: u64, reply_to: Option<u64>, ping: bool, mentions: &[u64]) -> Value {
    let mut obj = json!({"allowed_mentions":allowed_mentions(ping&&reply_to.is_some(),mentions)});
    if let Some(id) = reply_to {
        obj["message_reference"] = json!({"message_id":id.to_string(),"channel_id":channel.to_string(),"fail_if_not_exists":false});
    }
    obj
}

pub fn text_body(
    channel: u64,
    text: &str,
    reply_to: Option<u64>,
    ping: bool,
    mentions: &[u64],
) -> Value {
    let mut body = base(channel, reply_to, ping, mentions);
    body["content"] = Value::from(text);
    body["flags"] = Value::from(SUPPRESS_EMBEDS);
    body
}

fn expand(text: &str, assets: &Assets) -> String {
    let rendered = render_custom_emoji(text, &assets.emojis);
    if rendered.chars().count() <= DISCORD_LIMIT {
        rendered
    } else {
        text.to_owned()
    }
}

fn clip(text: &str) -> String {
    text.chars().take(DISCORD_LIMIT).collect()
}

fn id(data: &Value) -> Result<u64, DiscordError> {
    super::id(&data["id"]).ok_or_else(DiscordError::default)
}

fn card_body(channel: u64, text: &str, confirm: Option<i64>) -> Value {
    let mut body = text_body(channel, &clip(text), None, false, &[]);
    if let Some(rid) = confirm {
        body["components"] = json!([{"type":1,"components":[
            {"type":2,"label":"确认","style":3,"custom_id":button_id(true,rid)},
            {"type":2,"label":"取消","style":2,"custom_id":button_id(false,rid)}
        ]}]);
    }
    body
}

/// 非发起人点击时仅回应点击者。确认、取消或过期则替换原卡并清空按钮。
pub fn reminder_response(text: &str, replace: bool) -> Value {
    let mut data = json!({"content":clip(text),"allowed_mentions":allowed_mentions(false,&[])});
    if replace {
        data["components"] = json!([]);
        json!({"type":7,"data":data})
    } else {
        data["flags"] = json!(EPHEMERAL);
        json!({"type":4,"data":data})
    }
}

pub async fn typing(api: &impl Api, channel: u64) -> Result<(), DiscordError> {
    api.call("POST", &format!("/channels/{channel}/typing"), None)
        .await?;
    Ok(())
}

/// Ok(None) 表示反应成功。发出的消息才有可用于引用、去重的编号。
pub async fn send(
    api: &impl Api,
    channel: u64,
    out: Outgoing,
    assets: &Assets,
) -> Result<Option<u64>, DiscordError> {
    send_checked(api, channel, out, assets, &[], |_| true).await
}

/// 排队中的回复仍可撤销。由 REST 适配器在真正提交每条消息前做最后检查。
pub(crate) async fn send_checked(
    api: &impl Api,
    channel: u64,
    out: Outgoing,
    assets: &Assets,
    named_users: &[u64],
    valid: impl Fn(Submission) -> bool,
) -> Result<Option<u64>, DiscordError> {
    let path = format!("/channels/{channel}/messages");
    let body = match out {
        Outgoing::Text {
            text,
            reply_to,
            ping,
        } => text_body(channel, &expand(&text, assets), reply_to, ping, named_users),
        Outgoing::React { message_id, emoji } => {
            let reaction = resolve_reaction(&emoji, &assets.emojis);
            if reaction.is_empty()
                || reaction.contains(['/', '\\'])
                || reaction == "."
                || reaction == ".."
            {
                return Err(DiscordError::invalid());
            }
            let encoded = url::form_urlencoded::byte_serialize(reaction.as_bytes())
                .collect::<String>()
                .replace('+', "%20");
            api.call_checked(
                "PUT",
                &format!("{path}/{message_id}/reactions/{encoded}/@me"),
                None,
                valid,
            )
            .await?;
            return Ok(None);
        }
        Outgoing::Sticker {
            name,
            reply_to,
            ping,
        } => {
            let (_, sid) = assets
                .stickers
                .iter()
                .find(|(n, id)| n == &name && *id != 0)
                .ok_or_else(DiscordError::invalid)?;
            let mut body = base(channel, reply_to, ping, &[]);
            body["sticker_ids"] = json!([sid.to_string()]);
            body
        }
        Outgoing::File {
            filename,
            data,
            reply_to,
            ping,
        } => {
            let mut body = base(channel, reply_to, ping, &[]);
            body["attachments"] = json!([{"id":0,"filename":filename}]);
            let result = api
                .upload_checked(&path, body, &filename, data, valid)
                .await?;
            return id(&result).map(Some);
        }
        Outgoing::Card { text, confirm } => card_body(channel, &text, confirm),
    };
    let result = api.call_checked("POST", &path, Some(body), valid).await?;
    id(&result).map(Some)
}

/// 在 Delivery::begin 之前先定位私信频道，避免把定位期间已被取消的提醒发出去。
pub async fn open_dm(api: &impl Api, user: u64) -> Result<u64, DiscordError> {
    if user == 0 || user > i64::MAX as u64 {
        return Err(DiscordError::default());
    }
    let channel = api
        .call(
            "POST",
            "/users/@me/channels",
            Some(json!({"recipient_id":user.to_string()})),
        )
        .await?;
    // 目标无法核实时不得按明确拒收处理，否则群内发起的私信提醒会回退到原频道。
    if channel["type"] != 1
        || !channel["guild_id"].is_null()
        || channel["recipients"]
            .as_array()
            .is_none_or(|users| users.len() != 1 || id(&users[0]) != Ok(user))
    {
        return Err(DiscordError::default());
    }
    id(&channel)
}

/// 一次调用恰好尝试一次投递。回退决策由 Delivery::finish 原子执行。
pub async fn dispatch(
    api: &impl Api,
    msg: Dispatch,
    dm_channel: Option<u64>,
    assets: &Assets,
) -> (Outcome, Option<u64>) {
    dispatch_checked(api, msg, dm_channel, assets, |_| true).await
}

pub(crate) async fn dispatch_checked(
    api: &impl Api,
    msg: Dispatch,
    dm_channel: Option<u64>,
    assets: &Assets,
    valid: impl Fn(Submission) -> bool,
) -> (Outcome, Option<u64>) {
    let (channel, text, users) = match msg.destination {
        Destination::Dm(user) if user > 0 => {
            let Some(channel) = dm_channel.filter(|id| *id != 0) else {
                return (Outcome::Rejected, None);
            };
            (channel, clip(&msg.text), vec![])
        }
        Destination::Channel(channel) if channel > 0 => {
            let users = msg
                .mentions
                .into_iter()
                .filter_map(|id| u64::try_from(id).ok())
                .collect();
            (channel as u64, expand(&msg.text, assets), users)
        }
        _ => return (Outcome::Rejected, None),
    };
    let body = text_body(channel, &text, None, false, &users);
    match api
        .call_checked(
            "POST",
            &format!("/channels/{channel}/messages"),
            Some(body),
            valid,
        )
        .await
    {
        Ok(sent) => match id(&sent) {
            Ok(mid) => (Outcome::Sent, Some(mid)),
            Err(_) => (Outcome::Uncertain, None),
        },
        Err(err) if err.limited() => (Outcome::Later, None),
        Err(err) if err.rejected() => (Outcome::Rejected, None),
        Err(_) => (Outcome::Uncertain, None),
    }
}
