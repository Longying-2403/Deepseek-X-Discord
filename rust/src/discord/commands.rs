//! Discord 交互的纯数据边界。命令清单来自 Python 对照版本，不需要在线注册就可以检查。
//! 这里不接收 Discord 令牌，交互响应由外层一次性提交。
mod interaction;
mod personal;

use super::delivery::allowed_mentions;
use crate::textutil::{DISCORD_LIMIT, one_line};
use serde_json::{Value, json};
use std::sync::LazyLock;

pub use interaction::{Interaction, manages, parse};
pub use personal::{Context, personal};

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

fn registration(scope: &str, shared: bool) -> Value {
    fn descriptions(items: &mut Value, prefix: &str) {
        if let Some(options) = items.as_array_mut() {
            for item in options {
                let path = format!("{prefix}{}", item["name"].as_str().unwrap());
                if let Some(desc) = SCHEMA["shared_descriptions"].get(&path) {
                    item["description"] = desc.clone();
                }
                if let Some(children) = item.get_mut("options") {
                    descriptions(children, &format!("{path} "));
                }
            }
        }
    }
    let mut commands = SCHEMA[scope].clone();
    if shared {
        descriptions(&mut commands, "");
    }
    commands
}

/// 仅四个全局命令。主人命令不能随全局同步发布。
pub fn global(shared: bool) -> Value {
    let mut list = registration("global", shared);
    // 不改变 Python 对照清单的参数结构。Rust 测试程序只开放本地曲库。
    if let Some(group) = list
        .as_array_mut()
        .and_then(|groups| groups.iter_mut().find(|g| g["name"] == "ds-music"))
    {
        group["description"] = "在指定语音频道播放已授权的本地音频".into();
        if let Some(play) = group["options"]
            .as_array_mut()
            .and_then(|ops| ops.iter_mut().find(|c| c["name"] == "播放"))
        {
            play["description"] = "按名称从本地曲库点歌".into();
            play["options"][0]["description"] = "输入曲名或本地曲库中的文件名".into();
        }
    }
    list
}
/// 每个已配置的控制服务器独立安装一份。
pub fn control(shared: bool) -> Value {
    registration("control", shared)
}

/// 注册和回读共用同一份目标清单。控制命令只写入配置与已加入服务器的交集。
pub fn targets(
    r: &super::Restrictions,
    shared: bool,
) -> impl Iterator<Item = (Option<u64>, String, Value)> + '_ {
    let base = format!("/applications/{}", r.application);
    std::iter::once((None, format!("{base}/commands"), global(shared))).chain(
        r.controls
            .iter()
            .copied()
            .filter(|&gid| r.guild(gid))
            .map(move |gid| {
                (
                    Some(gid),
                    format!("{base}/guilds/{gid}/commands"),
                    control(shared),
                )
            }),
    )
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

pub fn choices(items: Vec<Value>) -> Value {
    let items: Vec<_> = items
        .into_iter()
        .filter_map(|mut item| {
            let label = one_line(item["name"].as_str()?, 100);
            if label.is_empty() || item["value"].is_null() {
                return None;
            }
            item["name"] = label.into();
            Some(item)
        })
        .take(25)
        .collect();
    json!({"type":8,"data":{"choices":items}})
}

/// 文本框只允许显式留空提交。缺失控件和空字符串在解析时区分。
pub fn modal(custom_id: &str, title: &str, label: &str, value: &str, limit: usize) -> Value {
    let limit = limit.clamp(1, 4000);
    let mut input =
        json!({"type":4,"custom_id":"text","style":2,"required":false,"max_length":limit});
    if !value.is_empty() {
        input["value"] = value.chars().take(limit).collect::<String>().into();
    }
    json!({"type":9,"data":{"custom_id":custom_id,"title":one_line(title,45),"components":[
        {"type":18,"label":one_line(label,45),"component":input}
    ]}})
}
