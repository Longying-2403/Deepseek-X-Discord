use super::{SCHEMA, reply};
use crate::discord::id;
use serde_json::{Value, json};

/// 不保留 token、原始成员对象或整条 Discord 事件。options 可能包含私信，避免派生 Debug。
pub struct Interaction {
    pub id: u64,
    pub kind: u64,
    pub user: u64,
    pub guild: Option<u64>,
    pub channel: u64,
    pub display_name: String,
    /// 点按钮、交弹窗的时候是空的。
    pub command: String,
    pub options: Value,
    pub custom_id: String,
}

/// 默认权限会受 Discord 管理界面的覆盖影响，命令执行前还要检查调用者的实际权限。
pub fn manages(event: &Value) -> bool {
    let bits = &event["member"]["permissions"];
    let value = bits
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| bits.as_u64())
        .unwrap_or(0);
    id(&event["guild_id"]).is_some() && (value & (0x08 | 0x20)) != 0
}

fn nodes(value: &Value) -> Option<&[Value]> {
    if value.is_null() {
        Some(&[])
    } else {
        value.as_array().map(Vec::as_slice)
    }
}

/// 按注册清单核对参数。旧菜单发来的子命令，不认识的、重复的参数都不收。
fn slash(options: &mut Value, data: &Value, definition: &Value) -> Option<()> {
    let defs = nodes(&definition["options"])?;
    for given in nodes(&data["options"])? {
        let name = given["name"].as_str()?;
        let def = (defs.iter()).find(|d| d["name"] == name && d["type"] == given["type"])?;
        let len = given["value"].as_str()?.chars().count() as u64;
        let limit = |key: &str, none| def[key].as_u64().unwrap_or(none);
        let fits = (limit("min_length", 0)..=limit("max_length", 6000)).contains(&len);
        if !fits || options.get(name).is_some() {
            return None;
        }
        options[name] = given["value"].clone();
    }
    Some(())
}

/// 按钮不带值；选单只收单选，选中的放在 options["value"]。
fn chosen(options: &mut Value, data: &Value) -> Option<()> {
    match nodes(&data["values"])? {
        [] => {}
        [one] => {
            let one = one.as_str().filter(|s| s.chars().count() <= 100)?;
            options["value"] = one.into();
        }
        _ => return None,
    }
    Some(())
}

/// Discord 既能回传新的 Label 组件，也能回传旧式 Action Row。选单只收单选，传上来的文件只记编号。
fn fields(options: &mut Value, data: &Value) -> Option<()> {
    let rows = data["components"].as_array()?;
    for row in rows {
        let children = match row["type"].as_u64()? {
            1 => row["components"].as_array()?.as_slice(),
            18 => std::slice::from_ref(&row["component"]),
            _ => return None,
        };
        for child in children {
            let value = match (child["type"].as_u64()?, nodes(&child["values"])?) {
                (4, _) => child["value"].as_str()?,
                (3 | 19, [one]) => one.as_str().filter(|s| s.chars().count() <= 100)?,
                _ => return None,
            };
            let key = child["custom_id"].as_str()?;
            if options.get(key).is_some() {
                return None;
            }
            options[key] = value.into();
        }
    }
    Some(())
}

/// 返回的错误是可直接交给 Discord 的临时回复。
pub fn parse(
    event: &Value,
    owner: Option<u64>,
    control_guild: Option<u64>,
) -> Result<Interaction, Value> {
    let kind = event["type"].as_u64().unwrap_or(0);
    let invalid = || reply("这个交互无效或已过期，请重新使用命令。");
    let guild = if event["guild_id"].is_null() {
        None
    } else {
        Some(id(&event["guild_id"]).ok_or_else(invalid)?)
    };
    let user = if guild.is_some() {
        &event["member"]["user"]
    } else {
        &event["user"]
    };
    let source = &event["channel"];
    let channel = id(&event["channel_id"])
        .or_else(|| id(&source["id"]))
        .ok_or_else(invalid)?;
    // Discord 私信只允许 Bot 与用户的一对一会话。上下文字段同时出现时必须互相吻合。
    if user["bot"] == true
        || (!event["context"].is_null() && event["context"] != if guild.is_some() { 0 } else { 1 })
        || (!source["id"].is_null() && id(&source["id"]) != Some(channel))
        || (!source["guild_id"].is_null() && id(&source["guild_id"]) != guild)
        || (guild.is_none() && !source["type"].is_null() && source["type"] != 1)
        || (guild.is_some() && matches!(source["type"].as_u64(), Some(1 | 3)))
    {
        return Err(invalid());
    }
    let name = [
        &event["member"]["nick"],
        &user["global_name"],
        &user["username"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|s| !s.trim().is_empty())
    .unwrap_or("某人");
    let data = &event["data"];
    let mut i = Interaction {
        id: id(&event["id"]).ok_or_else(invalid)?,
        kind,
        user: id(&user["id"]).ok_or_else(invalid)?,
        guild,
        channel,
        display_name: name.into(),
        command: String::new(),
        options: json!({}),
        custom_id: String::new(),
    };
    let controls = guild.is_some() && guild == control_guild && owner == Some(i.user);
    match kind {
        2 => {
            if data.get("type").is_some_and(|t| *t != 1) {
                return Err(invalid());
            }
            i.command = data["name"].as_str().ok_or_else(invalid)?.into();
            let scope = match i.command.as_str() {
                "dsowner" => {
                    if !controls {
                        return Err(reply("只有 bot 主人能在控制服务器使用这个命令。"));
                    }
                    "control"
                }
                "dsadmin" if !manages(event) => return Err(reply("需要管理服务器权限。")),
                "ds-music" if guild.is_none() => return Err(reply("请在服务器内使用这个命令。")),
                _ => "global",
            };
            let def = SCHEMA[scope]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["name"] == i.command)
                .ok_or_else(invalid)?;
            slash(&mut i.options, data, def).ok_or_else(invalid)?;
        }
        3 | 5 => {
            i.custom_id = data["custom_id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= 100)
                .ok_or_else(invalid)?
                .into();
            if (i.custom_id.starts_with("p8owner:") || i.custom_id.starts_with("news:"))
                && !controls
            {
                return Err(reply("只有 bot 主人能在控制服务器使用这个操作。"));
            }
            if i.custom_id.starts_with("p8admin:") && !manages(event) {
                return Err(reply("需要管理服务器权限。"));
            }
            if kind == 5 {
                fields(&mut i.options, data).ok_or_else(invalid)?;
            } else {
                chosen(&mut i.options, data).ok_or_else(invalid)?;
            }
        }
        _ => return Err(invalid()),
    }
    Ok(i)
}
