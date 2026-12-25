//! 宽容解析模型回复。无效输入与模型主动沉默需要走不同的处理路径。

mod fields;
mod history;
mod tools;
mod types;

pub use history::dump_actions;
pub use types::{Action, DesktopOp, MusicOp, ReminderOp, Removal, Scope, Target};

use crate::{
    memory::parse_memory_op,
    textutil::{DISCORD_LIMIT, split_for_discord},
};
use fields::*;
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, sync::LazyLock};

pub const MAX_ACTIONS: usize = 8;
pub const MAX_MESSAGES_PER_ROUND: usize = 5;
pub const MAX_MESSAGES_PER_REPLY: usize = MAX_MESSAGES_PER_ROUND;
pub const MAX_MESSAGE_CHARS: usize = DISCORD_LIMIT;
const MAX_QUERY_CHARS: usize = 200;
const MAX_PERSONA_PARSE_CHARS: usize = 8000;
const MAX_CARD_PARSE_CHARS: usize = 4000;
const MAX_MEMORY_OPS: usize = 3;
const MAX_DM_MEMORY_OPS: usize = 3;
/// 输出被截断时，最多往回试几个“写完整的地方”。
const MAX_SALVAGE_TRIES: usize = 200;

fn canonical(kind: &str) -> &str {
    match kind {
        "card" | "set_card" | "update_card" | "persona_card" | "人设卡" => "card",
        "who" | "lookup_card" | "find_card" | "card_lookup" | "查人设卡" => "who",
        "recall" | "history" | "look_back" => "recall",
        _ => kind,
    }
}

/// 隐私清理时也要检查未能解析、或排在第八项以后的动作。
pub fn mentions_kinds(raw: &str, kinds: &[&str]) -> bool {
    static TYPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)"type"[\s\x1c-\x1f]*:[\s\x1c-\x1f]*"([^"]*)""#).unwrap()
    });
    !kinds.is_empty()
        && TYPE.captures_iter(raw).any(|m| {
            let name = trim(&m[1]).to_lowercase();
            kinds
                .iter()
                .any(|&kind| kind == canonical(&name) || kind.eq_ignore_ascii_case(&name))
        })
}

fn response_body(content: &str) -> &str {
    let mut text = trim(content);
    if let Some(inner) = text.strip_prefix("```").and_then(|s| s.strip_suffix("```")) {
        text = if inner
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
        {
            trim(&inner[4..])
        } else {
            trim(inner)
        };
    }
    text
}

/// 判断是否真的写完，不能把未闭合数组中的单个对象当成完整回复。
pub fn complete_response(content: &str) -> bool {
    serde_json::from_str(response_body(content)).is_ok_and(|data| items(&data).is_some())
}

fn load(content: &str) -> Option<Value> {
    let text = response_body(content);
    serde_json::from_str(text).ok().or_else(|| {
        let obj = text.get(text.find('{')?..=text.rfind('}')?)?;
        serde_json::from_str(obj).ok()
    })
}

/// 写到一半被截断的 JSON：退回到最后一个写完整的字符串或括号，补上没闭合的括号再解析。
/// 写了一半的字符串（比如只写了一半的那条话）不要。
fn load_cut(content: &str) -> Option<Value> {
    let mut text = trim(content);
    if let Some(inner) = text.strip_prefix("```") {
        let tagged = inner
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("json"));
        text = trim(if tagged { &inner[4..] } else { inner });
    }
    let text = &text[text.find(['{', '['])?..];
    let mut closers = Vec::new();
    // 写完整到哪里，那里还有几层括号要补。
    let mut cuts = Vec::new();
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in text.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
                cuts.push((i + 1, closers.clone()));
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            '{' => closers.push('}'),
            '[' => closers.push(']'),
            '}' | ']' => {
                if closers.pop().is_none() {
                    break;
                }
                cuts.push((i + 1, closers.clone()));
                if closers.is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }
    // 停在键名后面之类的不成立，再往前退。
    cuts.iter()
        .rev()
        .take(MAX_SALVAGE_TRIES)
        .find_map(|(end, open)| {
            let tail: String = open.iter().rev().collect();
            serde_json::from_str(&format!("{}{tail}", &text[..*end])).ok()
        })
}

/// 补括号可能丢失作用范围、目标等字段。只要整段没写完，就只保留已闭合的回复文字。
pub fn salvage_response(content: &str) -> Option<(Vec<Action>, String)> {
    let full = serde_json::from_str(response_body(content)).ok();
    let replies_only = full.is_none();
    let data = full.or_else(|| load_cut(content))?;
    if !data.is_object() && !data.is_array() {
        return None;
    }
    let actions = parse_items(items(&data).unwrap_or_default(), replies_only).actions;
    let stored = dump_actions(&actions);
    Some((actions, stored))
}

fn items(data: &Value) -> Option<&[Value]> {
    match data {
        Value::Array(values) => Some(values),
        Value::Object(map) => {
            if ["action", "type"].iter().any(|key| {
                data[*key]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case("pass"))
            }) {
                return Some(&[]);
            }
            match map.get("actions") {
                Some(Value::Null) => Some(&[]),
                Some(Value::String(s))
                    if matches!(trim(s).to_lowercase().as_str(), "" | "none" | "pass") =>
                {
                    Some(&[])
                }
                Some(v) if v.is_object() || v.is_array() => Some(list(v)),
                None if map.contains_key("type") => Some(std::slice::from_ref(data)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// 纯文本兜底和结构化回复共用同一套分段规则。
pub fn reply_messages<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for text in raw {
        let left = MAX_MESSAGES_PER_REPLY - out.len();
        if left == 0 {
            break;
        }
        let text = take(trim(text), MAX_MESSAGE_CHARS * left);
        out.extend(
            split_for_discord(text, MAX_MESSAGE_CHARS)
                .into_iter()
                .take(left),
        );
    }
    out
}

fn persona_scope(raw: &Value) -> Option<Scope> {
    match word(raw).as_str() {
        "" | "auto" | "default" | "默认" | "这里" => None,
        "server" | "guild" | "whole server" | "all" | "服务器" | "全服务器" | "整个服务器"
        | "全服" | "本服务器" => Some(Scope::Server),
        _ => Some(Scope::Channel),
    }
}

#[derive(Default)]
struct Round {
    actions: Vec<Action>,
    changed: bool,
}

impl Round {
    fn count(&self, kind: &str) -> usize {
        self.actions.iter().filter(|a| a.kind() == kind).count()
    }

    fn reply(&mut self, item: &Value, target: Target) {
        let raw = if item["messages"].is_null() {
            first(item, &["message", "text", "content"])
        } else {
            &item["messages"]
        };
        if !raw.is_string() && !raw.is_array() {
            return;
        }
        let values = list(raw);
        let messages = reply_messages(values.iter().filter_map(Value::as_str));
        if !values
            .iter()
            .map(Value::as_str)
            .eq(messages.iter().map(|s| Some(s.as_str())))
        {
            self.changed = true;
        }
        if !messages.is_empty() {
            self.actions.push(Action::Reply { target, messages });
        }
    }

    fn push_unique(&mut self, action: Action) {
        if !self.actions.contains(&action) {
            self.actions.push(action);
        }
    }

    fn read_item(&mut self, item: &Value, replies_only: bool) {
        let Some(kind) = item.get("type").and_then(Value::as_str) else {
            return;
        };
        let to = number(&item["to"]);
        let target = Target {
            to,
            quote: to.is_some() && item["quote"] == true,
        };
        let query = || text_field(item, &["query", "q", "keywords", "text"]);
        let kind = trim(kind).to_lowercase();
        match canonical(&kind) {
            "reply" | "message" | "say" | "send" | "text" => self.reply(item, target),
            _ if replies_only => {}
            "react" | "reaction" | "emoji" => {
                let Some(emoji) = item["emoji"].as_str().map(trim) else {
                    return;
                };
                if (1..=64).contains(&emoji.chars().count())
                    && !self
                        .actions
                        .iter()
                        .any(|a| matches!(a, Action::React { to: other, .. } if *other == to))
                {
                    self.actions.push(Action::React {
                        to,
                        emoji: emoji.into(),
                    });
                }
            }
            "sticker" | "send_sticker" if self.count("sticker") == 0 => {
                if let Some(name) = text_field(item, &["name", "sticker", "text"]) {
                    self.actions.push(Action::Sticker { target, name });
                }
            }
            "meme" | "send_meme" | "表情包" if self.count("meme") == 0 => {
                if let Some(name) = text_field(item, &["name", "meme", "text"]) {
                    self.actions.push(Action::Meme { target, name });
                }
            }
            "image" | "find_image" | "image_search" | "search_image" | "picture" => {
                if let Some(query) = query() {
                    if self.count("image") == 0 {
                        self.actions.push(Action::Image { query });
                    }
                } else if kind == "image" {
                    self.pick(item, target);
                }
            }
            "pick" | "send_image" | "choose" | "choose_image" => self.pick(item, target),
            "persona" | "set_persona" | "change_persona" if self.count("persona") == 0 => {
                let text = first(item, &["text", "persona", "content"])
                    .as_str()
                    .map(|s| take(trim(s), MAX_PERSONA_PARSE_CHARS).into());
                self.actions.push(Action::Persona {
                    to,
                    text,
                    scope: persona_scope(&item["scope"]),
                    undo: affirmative(&item["undo"]),
                });
            }
            "card" => {
                let (Some(to), Some(text)) =
                    (to, first(item, &["text", "card", "content"]).as_str())
                else {
                    return;
                };
                if !self
                    .actions
                    .iter()
                    .any(|a| matches!(a, Action::Card { to: other, .. } if *other == to))
                {
                    self.actions.push(Action::Card {
                        to,
                        text: take(trim(text), MAX_CARD_PARSE_CHARS).into(),
                    });
                }
            }
            "dm_memory" | "private_memory" | "dm_note" | "私信记忆" => {
                if self.count("dm_memory") < MAX_DM_MEMORY_OPS
                    && let Some(op) = parse_memory_op(item)
                {
                    self.actions.push(Action::DmMemory(op));
                }
            }
            "remember"
                if ["channel", "from", "where"]
                    .iter()
                    .any(|k| item.get(*k).is_some()) =>
            {
                self.recall(item)
            }
            "memory" | "memo" | "long_memory" | "note" | "长期记忆" | "remember" => {
                if self.count("memory") < MAX_MEMORY_OPS
                    && let Some(op) = parse_memory_op(item)
                {
                    self.actions.push(Action::Memory(op));
                }
            }
            "who" => {
                let Some(name) = text_field(item, &["name", "who", "user", "query"]) else {
                    return;
                };
                if !self
                    .actions
                    .iter()
                    .any(|a| matches!(a, Action::Who { name: other } if *other == name))
                {
                    let stripped = trim(name.trim_start_matches(['@', '＠', ' ']));
                    let name = if stripped.is_empty() {
                        name
                    } else {
                        stripped.into()
                    };
                    self.actions.push(Action::Who { name });
                }
            }
            "music" | "play_music" | "song" | "play" | "点歌" | "放歌" => {
                tools::music(&mut self.actions, item, to)
            }
            "remind" | "reminder" | "remind_me" | "alarm" | "timer" | "提醒" => {
                tools::remind(&mut self.actions, item, to)
            }
            "desktop" | "computer" | "pc" | "电脑" => tools::desktop(&mut self.actions, item, to),
            "read" | "read_file" | "open" | "look" => {
                if let Some(to) = to {
                    self.push_unique(Action::Read { to });
                }
            }
            "search" | "web_search" | "websearch" | "google" | "lookup" => {
                if let Some(query) = query() {
                    self.push_unique(Action::Search { query });
                }
            }
            "recall" => self.recall(item),
            _ => {}
        }
    }

    fn pick(&mut self, item: &Value, target: Target) {
        if self.count("pick") == 0
            && let Some(image) = image_number(first(item, &["image", "pick", "index", "n"]))
        {
            self.actions.push(Action::Pick { target, image });
        }
    }

    fn recall(&mut self, item: &Value) {
        let Some(channel) = text_field(item, &["channel", "from", "where"]) else {
            return;
        };
        let channel = trim(channel.trim_start_matches(['#', '＃', ' ']));
        if !channel.is_empty() {
            let about = text_field(item, &["about", "query", "keywords"]);
            self.push_unique(Action::Recall {
                channel: channel.into(),
                about,
            });
        }
    }

    // 分段、图片和贴图共用整轮名额。到达上限后仍需保留表情、记忆等动作。
    fn limit_messages(&mut self) {
        let mut remaining = MAX_MESSAGES_PER_ROUND;
        self.actions.retain_mut(|a| {
            let keep = match a {
                Action::Reply { messages, .. } => {
                    if messages.len() > remaining {
                        messages.truncate(remaining);
                        self.changed = true;
                    }
                    remaining -= messages.len();
                    !messages.is_empty()
                }
                Action::Sticker { .. } | Action::Meme { .. } | Action::Pick { .. } => {
                    if remaining == 0 {
                        false
                    } else {
                        remaining -= 1;
                        true
                    }
                }
                _ => true,
            };
            self.changed |= !keep;
            keep
        });
    }
}

fn parse_items(items: &[Value], replies_only: bool) -> Round {
    let mut round = Round::default();
    for item in items.iter().take(MAX_ACTIONS) {
        round.read_item(item, replies_only);
    }
    round.limit_messages();
    round
}

fn parse(content: &str) -> Option<Round> {
    let data = load(content)?;
    Some(parse_items(items(&data)?, false))
}

/// 第二项为解析是否成功。空动作且成功表示模型选择沉默。
pub fn parse_actions(content: &str) -> (Vec<Action>, bool) {
    match parse(content) {
        Some(round) => (round.actions, true),
        None => (vec![], false),
    }
}

/// 明确写了不说话：动作是空的，或者只写了跳过。写了别的、只是认不出来的不算。
pub fn chose_silence(content: &str) -> bool {
    let pass = |item: &Value| {
        let kind = item["type"].as_str().unwrap_or_default();
        matches!(kind, "pass" | "skip" | "none" | "silence" | "ignore")
    };
    let data = load(content);
    (data.as_ref().and_then(items)).is_some_and(|all| all.iter().all(pass))
}

/// 没有历史文本表示解析失败。未分段、未裁剪时直接借用原文以保留缓存前缀。
pub fn parse_response(content: &str) -> (Vec<Action>, Option<Cow<'_, str>>) {
    let Some(round) = parse(content) else {
        return (vec![], None);
    };
    let stored = if round.changed {
        Cow::Owned(dump_actions(&round.actions))
    } else {
        Cow::Borrowed(content)
    };
    (round.actions, Some(stored))
}
