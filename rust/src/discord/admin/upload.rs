//! 上传只保留图片地址、名字和大小上限。解析任务不持有交互令牌、库路径或写权限。
use super::{bits, id, reply, rows};
use crate::{
    config::AppConfig,
    discord::{commands::Interaction, incoming::original_name},
    files::{MemeLibrary, Parser},
    net::Http,
    textutil::discord_safe,
};
use serde_json::Value;
use std::{io::ErrorKind, path::Path};

pub(in crate::discord) enum Edit {
    Upload {
        name: String,
        url: String,
        max: usize,
    },
    Delete(String),
}

pub(in crate::discord) enum Prepared {
    Upload(String, Vec<u8>),
    Delete(String),
}

impl Edit {
    pub(in crate::discord) fn parse(
        i: &Interaction,
        event: &Value,
        max: usize,
    ) -> Result<Self, Value> {
        if i.path == "表情包 删除" {
            return Ok(Self::Delete(
                i.options["名字"].as_str().unwrap_or("").trim().to_owned(),
            ));
        }
        let img = id(&i.options["图片"]).ok_or_else(|| reply("图片无效。"))?;
        let a = &event["data"]["resolved"]["attachments"][img.to_string()];
        if id(&a["id"]) != Some(img) {
            return Err(reply("找不到上传的图片。"));
        }
        if a["size"].as_u64().is_none_or(|n| n == 0 || n > max as u64) {
            return Err(reply(format!("请上传大小不超过 {max} 字节的图片。")));
        }
        let url = a["url"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .ok_or_else(|| reply("图片地址无效。"))?;
        let original = original_name(a).unwrap_or_default();
        let name = i.options["名字"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Path::new(&original).file_stem()?.to_str())
            .unwrap_or("")
            .to_owned();
        Ok(Self::Upload {
            name,
            url: url.to_owned(),
            max,
        })
    }

    pub(in crate::discord) async fn prepare(
        self,
        http: &impl Http,
        parser: &Parser,
    ) -> Result<Prepared, Value> {
        match self {
            Self::Delete(name) => Ok(Prepared::Delete(name)),
            Self::Upload { name, url, max } => {
                let hosts = ["cdn.discordapp.com", "media.discordapp.net"];
                let (bytes, _) = http
                    .fetch_patiently(&url, max, Some(&hosts))
                    .await
                    .map_err(|_| reply("下载图片失败。"))?;
                // 只核对能不能解码，存的是原图：转一遍会丢掉透明底和动图。
                parser
                    .data_uri_bytes(bytes.clone(), 64)
                    .await
                    .ok_or_else(|| reply("图片无效、太大或格式不支持。"))?;
                Ok(Prepared::Upload(name, bytes))
            }
        }
    }
}

// 成员 REST 响应不含交互的权限快照。按当前服主、全员角色和当前成员角色合并服务器权限。
pub(in crate::discord) fn can_manage(guild: &Value, member: &Value, user: u64) -> bool {
    if id(&member["user"]["id"]) != Some(user) || member["user"]["bot"] == true {
        return false;
    }
    if id(&guild["owner_id"]) == Some(user) {
        return true;
    }
    let (Some(gid), Some(roles)) = (id(&guild["id"]), member["roles"].as_array()) else {
        return false;
    };
    rows(&guild["roles"]).any(|role| {
        id(&role["id"]).is_some_and(|rid| rid == gid || roles.iter().any(|v| id(v) == Some(rid)))
            && bits(&role["permissions"]).is_some_and(|mask| mask & (0x08 | 0x20) != 0)
    })
}

pub(in crate::discord) fn denied() -> Value {
    reply("无法确认当前频道或管理服务器权限，表情包库未更改。")
}

impl Prepared {
    pub(in crate::discord) async fn save(
        self,
        guild: u64,
        cfg: &AppConfig,
        quiet: bool,
        valid: impl Fn() -> bool + Send + 'static,
    ) -> Value {
        let library = MemeLibrary::new(
            &cfg.bot.meme_dir,
            &cfg.bot.server_meme_dir,
            cfg.engine.image_max_bytes,
        );
        let folder = cfg.bot.meme_dir.clone();
        tokio::task::spawn_blocking(move || {
            if !valid() {
                return denied();
            }
            match self {
                Self::Upload(name, data) => match library.add_checked(guild, &name, &data, valid) {
                    Ok(m) => {
                        let mut text = format!(
                            "已加入这个服务器的表情包库：「{}」。它看名字决定什么时候发，名字写清楚是什么意思最好。",
                            discord_safe(&m.name)
                        );
                        if quiet {
                            text.push_str(
                                "\n⚠️ 但这里关掉了发图，它不会发：`/dsadmin 设置 参数:发图 值:开`",
                            );
                        }
                        reply(text)
                    }
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => denied(),
                    Err(err)
                        if matches!(err.kind(), ErrorKind::Other | ErrorKind::AlreadyExists) =>
                    {
                        reply(format!("没存成，{err}"))
                    }
                    Err(_) => reply("保存表情包失败。"),
                },
                Self::Delete(name) => match library.remove_checked(guild, &name, valid) {
                    Ok("removed") => reply(format!("已删除表情包「{name}」。")),
                    Ok("shared") => reply(format!(
                        "「{}」是通用库里的，要在 NAS 上的 `{folder}/` 文件夹里删。",
                        discord_safe(&name)
                    )),
                    Ok(_) => reply(format!(
                        "这个服务器没有叫「{}」的表情包（`/dsadmin 表情包 查看` 能看到全部）。",
                        discord_safe(&name)
                    )),
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => denied(),
                    Err(_) => reply("删除表情包失败。"),
                },
            }
        })
        .await
        .unwrap_or_else(|_| reply("处理表情包失败。"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_current_members_with_guild_management_rights_may_save() {
        let mut guild = json!({"id":"1","owner_id":"42","roles":[
            {"id":"1","permissions":"1024"},{"id":"11","permissions":"8"},
            {"id":"12","permissions":"32"},{"id":"13","permissions":"8192"}]});
        let member = |uid, roles: &[u64]| json!({"user":{"id":uid},"roles":roles});
        assert!(can_manage(&guild, &member(42, &[]), 42));
        assert!(!can_manage(&guild, &member(42, &[]), 43));
        assert!(can_manage(&guild, &member(43, &[11]), 43));
        assert!(can_manage(&guild, &member(43, &[12]), 43));
        assert!(!can_manage(&guild, &member(43, &[13]), 43));
        guild["roles"][0]["permissions"] = "32".into();
        assert!(can_manage(&guild, &member(43, &[]), 43));
        assert!(!can_manage(&guild, &Value::Null, 43));
    }
}
