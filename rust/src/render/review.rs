//! 摘要和记忆整理使用不同的可见内容。整理时不把附件正文当成发言，
//! 也不把人设卡或私信记忆写入助手的摘要。

use super::{history::raw_assistant, neutralize, neutralize_record, own_text};
use crate::{
    models::truthy,
    prompts::{BUBBLE_HEAD, HINT_FOLLOW, HINT_MENTION, HINT_PASSIVE, HINT_PROACTIVE, STALE_NOTE},
    textutil::{is_space, one_line},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

fn display(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(s) => Cow::Borrowed(s),
        Value::Null => Cow::Borrowed("None"),
        Value::Bool(true) => Cow::Borrowed("True"),
        Value::Bool(false) => Cow::Borrowed("False"),
        _ => Cow::Owned(value.to_string()),
    }
}

fn music(action: &Value) -> Option<String> {
    let query = &action["query"];
    let op = action["op"].as_str()?;
    Some(match op {
        "play" => format!(
            "点了歌「{}」",
            action.get("query").map(display).unwrap_or_default()
        ),
        "remove" if truthy(query) => format!("从播放队列里删了「{}」", display(query)),
        "remove" if !action["index"].is_null() => {
            format!("从播放队列里删了第 {} 首", display(&action["index"]))
        }
        "remove" => "从播放队列里删了刚点的歌".into(),
        "skip" => "切了歌".into(),
        "pause" => "暂停了放歌".into(),
        "resume" => "继续放歌".into(),
        "stop" => "停止放歌".into(),
        "queue" => "看了播放队列".into(),
        "clear" => "清空了播放队列".into(),
        _ => return None,
    })
}

fn describe(a: &Value, name: &str) -> Option<String> {
    let field = |key: &str| a.get(key).map(display).unwrap_or_default();
    let to = display(&a["to"]);
    let prefix = if a["to"].is_null() {
        String::new()
    } else {
        format!("（回复 #{to}）")
    };
    Some(match a["type"].as_str()? {
        "reply" => {
            let said = match &a["messages"] {
                Value::String(s) => s.clone(),
                Value::Array(xs) => xs.iter().map(display).collect::<Vec<_>>().join(" / "),
                _ => String::new(),
            };
            format!("{name}{prefix}：{said}")
        }
        "react" => format!("{name} 给 #{to} 加了表情 {}", field("emoji")),
        "read" => format!("{name} 打开了 #{to} 的文件或链接"),
        "sticker" => format!("{name}{prefix} 发了贴图「{}」", field("name")),
        "meme" => format!("{name}{prefix} 发了表情包「{}」", field("name")),
        "pick" => format!("{name}{prefix} 发了一张网上找的图"),
        "image" => format!("{name} 上网找了「{}」的图", field("query")),
        "persona" => format!("{name} 想按 #{to} 的要求改人设"),
        "card" => format!("{name} 按 #{to} 的要求改了他的人设卡"),
        "memory" if truthy(&a["add"]) => format!("{name} 记下了一条长期记忆：{}", field("add")),
        "memory" if !a["edit"].is_null() => format!(
            "{name} 改了第 {} 条长期记忆：{}",
            field("edit"),
            field("text")
        ),
        "memory" if !a["delete"].is_null() => {
            format!("{name} 删了第 {} 条长期记忆", field("delete"))
        }
        "who" => format!("{name} 查了「{}」的人设卡", field("name")),
        "music" => format!("{name} {}", music(a)?),
        _ => return None,
    })
}

/// 旧历史可能超过本版的动作条数上限，摘要按原样读取，不再套用新消息的解析和裁剪规则。
pub fn assistant_text(content: &str, name: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(content) else {
        return String::new();
    };
    data["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|action| describe(action, name))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn review_bot_lines(content: &Value, name: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in assistant_text(&raw_assistant(content), name).split('\n') {
        if line.trim_matches(is_space).is_empty() {
            continue;
        }
        if !line.starts_with(name)
            && let Some(last) = lines.last_mut()
        {
            last.push(' ');
            last.push_str(line);
        } else {
            lines.push(line.into());
        }
    }
    lines
        .iter()
        .map(|line| neutralize(&one_line(line, 600)))
        .collect()
}

pub fn review_text(content: &Value) -> Vec<String> {
    static STALE: LazyLock<Regex> = LazyLock::new(|| {
        let (start, end) = STALE_NOTE.split_once("{minutes}").unwrap();
        Regex::new(&format!(
            r"^{}\d+{}$",
            regex::escape(start),
            regex::escape(end)
        ))
        .unwrap()
    });
    let mention_tail = HINT_MENTION.split_once("{targets}").unwrap().1.trim_start();
    let mut out = Vec::new();
    let mut fenced = false;
    for line in own_text(content).split('\n') {
        if fenced {
            fenced = line != ">>>";
        } else if line == "<<<" {
            fenced = true;
            out.push("（内容略）".into());
        } else if !line.trim_matches(is_space).is_empty()
            && !matches!(line, HINT_PROACTIVE | HINT_FOLLOW | HINT_PASSIVE)
            && !line.starts_with(BUBBLE_HEAD)
            && !STALE.is_match(line)
            && !(line.starts_with("（#") && line.ends_with(mention_tail))
        {
            out.push(line.into());
        }
    }
    out
}

#[derive(Deserialize)]
pub struct ReviewPerson {
    pub name: String,
    pub sids: Vec<i32>,
    pub card: Option<String>,
}

/// None 表示没有权限或功能未开启。Some(空列表) 表示可用但尚无记录。
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ReviewInput {
    pub people: Option<Vec<ReviewPerson>>,
    pub memories: Option<Vec<(usize, String)>>,
    pub dm_memories: Option<Vec<(usize, String, bool)>>,
    pub foreign: HashMap<usize, String>,
    pub lines: Vec<String>,
}

pub fn render_review_input(input: &ReviewInput) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(people) = &input.people {
        out.push("【说过话的人】".into());
        for ReviewPerson { name, sids, card } in people {
            let ids = sids
                .iter()
                .take(20)
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join("、");
            let who = format!("{}（消息：{ids}）", neutralize(&one_line(name, 48)));
            if let Some(text) = card.as_ref().filter(|s| !s.is_empty()) {
                out.extend([
                    format!("{who}现在的人设卡："),
                    "<<<".to_owned(),
                    neutralize_record(text.trim_matches(is_space)),
                    ">>>".into(),
                ]);
            } else {
                out.push(format!("{who}：还没有人设卡"));
            }
        }
        if people.is_empty() {
            out.push("（这段记录里没有能记人设卡的人）".into());
        }
    }
    if let Some(memories) = &input.memories {
        out.push("【长期记忆】".into());
        for (no, text) in memories {
            let source = input
                .foreign
                .get(no)
                .map_or_else(|| " ".into(), |s| format!("〔「{}」记的〕", neutralize(s)));
            out.push(format!(
                "({no}){source}{}",
                neutralize_record(&one_line(text, 300))
            ));
        }
        if memories.is_empty() {
            out.push("（还没有）".into());
        }
    }
    if let Some(entries) = &input.dm_memories {
        out.push("【他的私信记忆】".into());
        for (no, text, sensitive) in entries {
            let suffix = if *sensitive { "〔敏感〕" } else { "" };
            out.push(format!(
                "({no}) {}{suffix}",
                neutralize_record(&one_line(text, 300))
            ));
        }
        if entries.is_empty() {
            out.push("（还没有）".into());
        }
    }
    out.push("【聊天记录】".into());
    out.extend_from_slice(&input.lines);
    out.join("\n")
}
