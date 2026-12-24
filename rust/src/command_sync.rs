//! 启动时各命令范围独立核对。网络故障不能证明服务器仍在使用安全的命令清单。
use super::Result;
use dsbot::discord::{
    Restrictions, commands, id,
    rest::{Api, DiscordError},
};
use serde_json::Value;
use std::time::Duration;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Explicit,
    Startup,
}

#[derive(Debug, PartialEq, Eq)]
enum Verified {
    ReadBack,
    Existing,
    WriteReceipt,
}

fn items(value: &Value) -> Option<&[Value]> {
    if value.is_null() {
        Some(&[])
    } else {
        value.as_array().map(Vec::as_slice)
    }
}

fn flag(value: &Value) -> Option<bool> {
    if value.is_null() {
        Some(false)
    } else {
        value.as_bool()
    }
}

// Discord 会增添元数据、忽略空数组和默认值。描述文字和排列顺序不影响本地交互解析。
fn options_match(actual: &Value, expected: &Value) -> bool {
    let (Some(actual), Some(expected)) = (items(actual), items(expected)) else {
        return false;
    };
    actual.len() == expected.len()
        && expected.iter().all(|def| {
            let Some(arg) = actual
                .iter()
                .find(|arg| arg["name"] == def["name"] && arg["type"] == def["type"])
            else {
                return false;
            };
            for key in ["required", "autocomplete"] {
                if flag(&arg[key]) != flag(&def[key]) {
                    return false;
                }
            }
            let (Some(choices), Some(wanted)) = (items(&arg["choices"]), items(&def["choices"]))
            else {
                return false;
            };
            choices.len() == wanted.len()
                && wanted.iter().all(|opt| {
                    choices
                        .iter()
                        .any(|item| item["value"] == opt["value"] && item["name"] == opt["name"])
                })
                && ["min_value", "max_value", "min_length", "max_length"]
                .iter()
                .all(|&key| arg[key] == def[key])
                && matches!((items(&arg["channel_types"]), items(&def["channel_types"])),
                    (Some(got), Some(want)) if got.len() == want.len() && want.iter().all(|v| got.contains(v)))
                && options_match(&arg["options"], &def["options"])
        })
}

fn scope_matches(cmd: &Value, def: &Value, app: u64, guild: Option<u64>) -> bool {
    // 请求路径由已核验的身份和入服列表生成。响应若携带范围字段，必须与该路径一致。
    if (!cmd["application_id"].is_null() && id(&cmd["application_id"]) != Some(app))
        || (!cmd["guild_id"].is_null() && (guild.is_none() || id(&cmd["guild_id"]) != guild))
    {
        return false;
    }
    // 本地权限位以数字表示，Discord 的响应使用十进制字符串。
    let permissions = &cmd["default_member_permissions"];
    let permissions_match = match def["default_member_permissions"].as_u64() {
        Some(bits) => id(permissions) == Some(bits),
        None => permissions.is_null(),
    };
    if !permissions_match {
        return false;
    }
    let direct = guild.is_none() && def["dm_permission"] == true;
    if !cmd["dm_permission"].is_null() && cmd["dm_permission"] != direct {
        return false;
    }
    if !cmd["contexts"].is_null() {
        if !items(&cmd["contexts"]).is_some_and(|list| {
            matches!(list, [c] if *c == 0 || direct && *c == 1)
                || direct
                    && list.len() == 2
                    && list.contains(&Value::from(0))
                    && list.contains(&Value::from(1))
        }) {
            return false;
        }
    } else if guild.is_none() && cmd["dm_permission"].is_null() {
        return false;
    }
    // 应用允许装给个人时，没写范围的命令会带上 [0, 1]，照样能在服务器里用。
    cmd["integration_types"].is_null()
        || items(&cmd["integration_types"]).is_some_and(|all| all.contains(&Value::from(0)))
}

// 启动可接受已有清单缺少某些顶层命令。每个仍在使用的命令必须具有完整且兼容的参数树。
fn compatible(actual: &Value, expected: &Value, app: u64, guild: Option<u64>) -> bool {
    let (Some(actual), Some(expected)) = (actual.as_array(), expected.as_array()) else {
        return false;
    };
    let mut seen = std::collections::HashSet::new();
    actual.iter().all(|cmd| {
        let Some(def) = expected.iter().find(|def| def["name"] == cmd["name"]) else {
            return false;
        };
        seen.insert(cmd["name"].as_str())
            && cmd["type"] == 1
            && scope_matches(cmd, def, app, guild)
            && options_match(&cmd["options"], &def["options"])
    })
}

fn retryable(err: DiscordError) -> bool {
    matches!(err.status, None | Some(408 | 429 | 500..=599))
}

// 兼容性检查已排除越界和重复命令。即使顶层命令数相同，缺少私信或服务器入口仍属部分同步。
fn complete(data: &Value, expected: &Value) -> bool {
    let (Some(actual), Some(wanted)) = (data.as_array(), expected.as_array()) else {
        return false;
    };
    actual.len() == wanted.len()
        && actual.iter().all(|cmd| {
            let Some(contexts) = cmd["contexts"].as_array() else {
                // 旧回执只有 dm_permission，范围已在 scope_matches 中核验。
                return true;
            };
            wanted
                .iter()
                .find(|def| def["name"] == cmd["name"])
                .is_some_and(|def| {
                    contexts.len() == if def["dm_permission"] == true { 2 } else { 1 }
                })
        })
}

// 写入和回读单独重试，临时读取失败不应再次覆盖整组命令。
async fn request(
    api: &impl Api,
    mode: Mode,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> std::result::Result<Value, DiscordError> {
    let response = api.call(method, path, body.cloned()).await;
    if let Err(err) = response
        && mode == Mode::Startup
        && retryable(err)
    {
        eprintln!("命令同步 {method} {path} 失败，稍后重试一次，{err}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        return api.call(method, path, body.cloned()).await;
    }
    response
}

async fn group(
    api: &impl Api,
    mode: Mode,
    path: &str,
    expected: &Value,
    app: u64,
    guild: Option<u64>,
) -> Result<Verified> {
    let write = request(api, mode, "PUT", path, Some(expected)).await;
    let receipt = match &write {
        Ok(data) if data.is_array() && !compatible(data, expected, app, guild) => {
            return Err("命令写入回执的范围、权限或参数不符，已停止启动".into());
        }
        Ok(data) => complete(data, expected),
        Err(err) if mode == Mode::Explicit || err.status == Some(401) => return Err((*err).into()),
        Err(err) => {
            eprintln!("命令写入失败（{path}），{err}");
            false
        }
    };
    match request(api, mode, "GET", path, None).await {
        Ok(data) if !compatible(&data, expected, app, guild) => {
            Err("命令范围、权限或参数与本地清单不符，已停止启动".into())
        }
        Ok(data) if write.is_ok() && complete(&data, expected) => Ok(Verified::ReadBack),
        Ok(_) if mode == Mode::Startup => Ok(Verified::Existing),
        Ok(_) => Err("Discord 返回的命令清单不完整".into()),
        Err(err) if mode == Mode::Startup && retryable(err) => {
            eprintln!("命令回读失败（{path}），{err}");
            if receipt {
                return Ok(Verified::WriteReceipt);
            }
            Err("无法核验现有命令，已停止启动".into())
        }
        Err(err) => Err(err.into()),
    }
}

pub async fn sync(api: &impl Api, r: &Restrictions, shared: bool, mode: Mode) -> Result<()> {
    for (guild, path, expected) in commands::targets(r, shared) {
        match group(api, mode, &path, &expected, r.application, guild)
            .await
            .map_err(|e| format!("同步命令失败（{path}），{e}"))?
        {
            Verified::ReadBack => println!("命令回读通过（{path}）"),
            Verified::Existing => {
                eprintln!("命令同步未完成（{path}），已核验现有命令，部分命令可能不可用")
            }
            Verified::WriteReceipt => eprintln!("命令回读暂不可用（{path}），已核验此次写入回执"),
        }
    }
    Ok(())
}
