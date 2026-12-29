//! 上传只保留图片地址、名字和大小上限。解析任务不持有交互令牌、库路径或写权限。
use super::{
    bits, id, library, lists,
    panel::{Click, PREFIX},
    rows,
};
use crate::{
    config::AppConfig,
    discord::{
        commands::Interaction,
        incoming::original_name,
        ui::{self, Tone},
    },
    files::Parser,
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

/// 面板上的表情包那一页。存图、删图在后台做，做完用它更新原来的面板。
#[derive(Clone, Default)]
pub(in crate::discord) struct Board {
    prefix: String,
    guild: u64,
    page: usize,
}

impl Board {
    /// 只认上传弹窗和删除按钮，别的操作不用排队。
    pub(in crate::discord) fn of(i: &Interaction) -> Option<Self> {
        let click = Click::parse(&i.custom_id)?;
        let page = match (i.kind, click.verb) {
            (5, "img-new") => 0,
            (3, "img-del") => click.number(1),
            _ => return None,
        };
        Some(Self {
            prefix: format!("{PREFIX}{}:", click.code),
            guild: i.guild?,
            page,
        })
    }

    pub(in crate::discord) fn show(&self, cfg: &AppConfig, quiet: bool, notice: &str) -> Value {
        let page = lists::memes(&self.prefix, cfg, self.guild, quiet, self.page, notice);
        ui::panel(true, Tone::Normal, page)
    }
}

/// 出错时返回写给管理员看的一句话。
type Outcome<T> = Result<T, String>;

impl Edit {
    /// 开始做之前先写在面板上的话。
    pub(in crate::discord) fn doing(&self) -> &'static str {
        match self {
            Self::Upload { .. } => "⏳ 正在保存这张图……",
            Self::Delete(_) => "⏳ 正在删……",
        }
    }

    pub(in crate::discord) fn parse(
        i: &Interaction,
        event: &Value,
        cfg: &AppConfig,
    ) -> Outcome<Self> {
        let click = Click::parse(&i.custom_id).ok_or("这个按钮已经过期了。")?;
        if click.verb == "img-del" {
            let guild = i.guild.unwrap_or_default();
            let name = lists::own_meme(cfg, guild, click.arg(0));
            return name.map(Self::Delete).ok_or_else(|| GONE.into());
        }
        let max = cfg.engine.image_max_bytes;
        let img = id(&i.options["image"]).ok_or("⚠️ 图片无效。")?;
        let a = &event["data"]["resolved"]["attachments"][img.to_string()];
        if id(&a["id"]) != Some(img) {
            return Err("⚠️ 找不到上传的图片。".into());
        }
        if a["size"].as_u64().is_none_or(|n| n == 0 || n > max as u64) {
            let limit = max / 1_000_000;
            return Err(format!("⚠️ 没存：图片太大了，要在 {limit} MB 以内。"));
        }
        let url = a["url"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .ok_or("⚠️ 图片地址无效。")?;
        let original = original_name(a).unwrap_or_default();
        let name = i.options["name"]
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
    ) -> Outcome<Prepared> {
        match self {
            Self::Delete(name) => Ok(Prepared::Delete(name)),
            Self::Upload { name, url, max } => {
                let hosts = ["cdn.discordapp.com", "media.discordapp.net"];
                let (bytes, _) = http
                    .fetch_patiently(&url, max, Some(&hosts))
                    .await
                    .map_err(|_| "⚠️ 没存成：图片下载失败，请再传一次。")?;
                // 只核对能不能解码，存的是原图：转一遍会丢掉透明底和动图。
                parser
                    .data_uri_bytes(bytes.clone(), 64)
                    .await
                    .ok_or("⚠️ 没存：图片无效、太大或格式不支持。")?;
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

const GONE: &str = "这张已经不在了。";
pub(in crate::discord) const DENIED: &str =
    "⚠️ 无法确认当前频道或管理服务器权限，表情包库没有改动。";

impl Prepared {
    pub(in crate::discord) async fn save(
        self,
        guild: u64,
        cfg: &AppConfig,
        valid: impl Fn() -> bool + Send + 'static,
    ) -> String {
        let library = library(cfg);
        tokio::task::spawn_blocking(move || {
            if !valid() {
                return DENIED.into();
            }
            match self {
                Self::Upload(name, data) => match library.add_checked(guild, &name, &data, valid) {
                    Ok(m) => format!("✅ 已加上「{}」", discord_safe(&m.name)),
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => DENIED.into(),
                    Err(err)
                        if matches!(err.kind(), ErrorKind::Other | ErrorKind::AlreadyExists) =>
                    {
                        format!("⚠️ 没存成，{err}")
                    }
                    Err(_) => "⚠️ 保存表情包失败。".into(),
                },
                Self::Delete(name) => match library.remove_checked(guild, &name, valid) {
                    Ok("removed") => format!("✅ 已删掉「{}」", discord_safe(&name)),
                    Ok(_) => GONE.into(),
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => DENIED.into(),
                    Err(_) => "⚠️ 删除表情包失败。".into(),
                },
            }
        })
        .await
        .unwrap_or_else(|_| "⚠️ 处理表情包失败。".into())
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
