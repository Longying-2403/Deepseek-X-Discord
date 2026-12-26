//! 启动同步使用 Discord 返回的已加入服务器清单。网关上线后由各服快照确定实时范围。
use super::{
    id,
    rest::{Api, DiscordError},
};
use serde_json::Value;

pub struct Restrictions {
    pub application: u64,
    pub owner: u64,
    pub controls: Vec<u64>,
    pub guilds: Vec<u64>,
    /// 空清单本身不会开放频道，生产调用方还要显式启用 Bot::with_joined_guilds。
    pub channels: Vec<u64>,
    pub direct_messages: bool,
}

impl Restrictions {
    pub(super) fn guild(&self, g: u64) -> bool {
        self.guilds.contains(&g)
    }

    pub(super) fn command_guild<'g>(&self, g: &'g Value) -> std::borrow::Cow<'g, Value> {
        if self.channels.is_empty() {
            return std::borrow::Cow::Borrowed(g);
        }
        let mut visible = g.clone();
        for key in ["channels", "threads"] {
            if let Some(list) = visible[key].as_array_mut() {
                list.retain(|v| id(&v["id"]).is_some_and(|cid| self.channels.contains(&cid)));
            }
        }
        std::borrow::Cow::Owned(visible)
    }
}

/// 写入命令之前，先问 Discord 这个 Token 是谁，指定了应用就核对是不是它。
/// 保留配置中的控制服用于后续入服鉴权。
pub async fn production(
    api: &impl Api,
    application: Option<u64>,
    owner: u64,
    controls: &[u64],
) -> Result<Restrictions, DiscordError> {
    let me = api.call("GET", "/users/@me", None).await?;
    let own = id(&me["id"]).ok_or_else(DiscordError::invalid)?;
    if application.is_some_and(|expected| expected != own)
        || me["bot"] != true
        || std::iter::once(&owner)
            .chain(controls)
            .any(|&n| n == 0 || n > i64::MAX as u64)
    {
        return Err(DiscordError::invalid());
    }

    let mut guilds = Vec::new();
    let mut after = 0;
    loop {
        let path = format!("/users/@me/guilds?limit=200&after={after}");
        let data = api.call("GET", &path, None).await?;
        let page = data
            .as_array()
            .filter(|v| v.len() <= 200)
            .ok_or_else(DiscordError::invalid)?;
        let mut next = after;
        for guild in page {
            let gid = id(&guild["id"])
                .filter(|&g| g > after)
                .ok_or_else(DiscordError::invalid)?;
            next = next.max(gid);
            guilds.push(gid);
        }
        if page.len() < 200 {
            break;
        }
        after = next;
    }
    Ok(Restrictions {
        application: own,
        owner,
        controls: controls.to_vec(),
        guilds,
        channels: Vec::new(),
        direct_messages: true,
    })
}
