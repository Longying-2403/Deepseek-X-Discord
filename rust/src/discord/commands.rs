//! Discord 交互的纯数据边界。命令清单写在 commands/schema.json，不需要在线注册就可以检查。
//! 这里不接收 Discord 令牌，交互响应由外层一次性提交。
mod interaction;
mod personal;

use super::delivery::allowed_mentions;
use crate::textutil::DISCORD_LIMIT;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub use interaction::{Interaction, manages, parse};
pub use personal::{Context, Effect, personal};
pub(super) use personal::{Need, need};

pub(super) fn estimate_note(count: u64) -> String {
    if count == 0 {
        String::new()
    } else {
        format!("（含 {count} 笔待核对估算）")
    }
}

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("commands/schema.json")).expect("内置 Discord 命令清单损坏")
});

/// 所有人能用的 /ds、/ds-music，和管理员的 /dsadmin。主人的不能随全局一起发布。
pub fn global() -> Value {
    SCHEMA["global"].clone()
}
/// 主人的 /dsowner，每个已配置的控制服务器各装一份。
pub fn control() -> Value {
    SCHEMA["control"].clone()
}

/// 注册和回读共用同一份目标清单。控制命令只写入配置与已加入服务器的交集。
pub fn targets(r: &super::Restrictions) -> impl Iterator<Item = (Option<u64>, String, Value)> + '_ {
    let base = format!("/applications/{}", r.application);
    let servers = r.controls.iter().copied().filter(|&gid| r.guild(gid));
    std::iter::once((None, format!("{base}/commands"), global())).chain(servers.map(move |gid| {
        (
            Some(gid),
            format!("{base}/guilds/{gid}/commands"),
            control(),
        )
    }))
}

/// 普通命令结果仅发起者可见，任何用户输入和名字都不触发提及。
pub fn reply(text: impl AsRef<str>) -> Value {
    let mut text = text.as_ref();
    if text.is_empty() {
        text = "已处理。";
    }
    let content = if let Some((at, _)) = text.char_indices().nth(DISCORD_LIMIT) {
        let mut short = text[..at].to_owned();
        short.pop();
        short.push('…');
        short
    } else {
        text.to_owned()
    };
    json!({"type":4,"data":{"content":content,"flags":64,"allowed_mentions":allowed_mentions(false,&[])}})
}
