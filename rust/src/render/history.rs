//! 频道历史、共享状态和音乐状态。旧版本的时间行仍可读。

use super::{content_text, is_deleted_line};
use crate::{
    actions::{Action, parse_actions},
    models::{ChatMessage, Role},
    prompts::{EDITED_MARK, MUSIC_IDLE, MUSIC_NOW},
    textutil::{is_space, one_line},
};
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, sync::LazyLock};

pub(super) const LIST_HEAD: &str = "（能翻记录的别的频道：";
pub(super) const LIST_EMPTY: &str = "（现在没有能翻记录的别的频道）";
pub(super) const MUSIC_NOW_START: &str = "（现在语音频道";
const MUSIC_AT_IDLE: &str = "的语音频道没在放歌。）";

static MUSIC_AT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^（现在「.{1,100}?」的语音频道").unwrap());
static STAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^【(?:\d{4}-)?\d{2}-\d{2}(?: 周[一二三四五六日])? \d{2}:\d{2}[^】]*】").unwrap()
});
static MESSAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\d+ ").unwrap());
static REPLY_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" ↪(#\d+|\(更早的消息\))").unwrap());

pub(super) fn music_line(line: &str) -> bool {
    line.starts_with(MUSIC_NOW_START) || MUSIC_AT.is_match(line)
}

pub(super) fn music_text(line: &str) -> Option<&str> {
    if !line.starts_with(MUSIC_NOW_START) {
        return None;
    }
    line.strip_prefix(MUSIC_NOW.split_once('{')?.0)?
        .strip_suffix('）')
}

pub fn render_channel_list(names: &[String], hidden: usize) -> Vec<String> {
    if names.is_empty() {
        return vec![LIST_EMPTY.into()];
    }
    let mut out = vec![LIST_HEAD.into()];
    out.extend(names.iter().map(|name| format!("  {name}")));
    if hidden != 0 {
        out.push(format!("  （还有 {hidden} 个没列出来）"));
    }
    out.push("）".into());
    out
}

pub fn last_listed(turns: &[ChatMessage]) -> Option<Vec<String>> {
    for turn in turns.iter().rev().filter(|turn| turn.role == Role::User) {
        let text = content_text(&turn.content);
        let lines: Vec<_> = text.split('\n').collect();
        for (index, &line) in lines.iter().enumerate().rev() {
            if line == LIST_EMPTY {
                return Some(Vec::new());
            }
            if line == LIST_HEAD {
                return Some(
                    lines[index + 1..]
                        .iter()
                        .map_while(|s| s.strip_prefix("  "))
                        .filter(|s| !s.starts_with("（还有"))
                        .map(str::to_owned)
                        .collect(),
                );
            }
        }
    }
    None
}

pub fn last_music_line(turns: &[ChatMessage]) -> Option<String> {
    previous_music(
        turns
            .iter()
            .rev()
            .filter(|t| t.role == Role::User)
            .map(|t| &t.content),
    )
}

/// 从新到旧，只遍历当前可见的来源，避免为每轮复制整份历史及内嵌图片。
pub(crate) fn previous_music<'a>(contents: impl Iterator<Item = &'a Value>) -> Option<String> {
    for content in contents {
        let text = content_text(content);
        let mut fenced = false;
        let mut found = None;
        for line in text.split('\n') {
            if fenced {
                fenced = line != ">>>";
            } else if line == "<<<" {
                fenced = true;
            } else if music_line(line) {
                found = Some(line);
            }
        }
        if let Some(line) = found {
            // 最后一条明确表示停止时，不能回退到更早的播放状态。
            return (line != MUSIC_IDLE && !line.ends_with(MUSIC_AT_IDLE)).then(|| line.into());
        }
    }
    None
}

pub(super) fn raw_assistant(content: &Value) -> Cow<'_, str> {
    match content {
        Value::String(s) => Cow::Borrowed(s),
        _ => Cow::Owned(content.to_string()),
    }
}

/// 翻频道记录时只给出可见消息。文件、提示、人设卡和本频道的短编号不跨频道传播。
pub fn history_lines(turns: &[ChatMessage], bot_name: &str) -> Vec<String> {
    numbered_history(turns, bot_name)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

pub(crate) fn assistant_messages(content: &Value) -> Vec<String> {
    let mut said = Vec::new();
    for action in parse_actions(&raw_assistant(content)).0 {
        match action {
            Action::Reply { messages, .. } => said.extend(messages),
            Action::Sticker { name, .. } => said.push(format!("[贴图: {name}]")),
            Action::Meme { name, .. } => said.push(format!("[表情包: {name}]")),
            Action::Pick { .. } => said.push("[图片]".into()),
            _ => {}
        }
    }
    said
}

/// 同时给出群友那几行的短编号，翻记录后只盯着读到的几条有没有被删改。
pub fn numbered_history(turns: &[ChatMessage], bot_name: &str) -> Vec<(Option<i64>, String)> {
    let mut out: Vec<(Option<i64>, String)> = Vec::new();
    for turn in turns {
        if turn.role == Role::Assistant {
            let said = assistant_messages(&turn.content);
            if !said.is_empty() {
                let text = said
                    .iter()
                    .map(|s| one_line(s, 300))
                    .collect::<Vec<_>>()
                    .join(" / ");
                out.push((None, format!("{bot_name}：{text}")));
            }
            continue;
        }
        if turn.role != Role::User {
            continue;
        }
        let mut fenced = false;
        let mut continuing = false;
        for line in content_text(&turn.content).split('\n') {
            if line == "<<<" {
                fenced = true;
                continuing = false;
            } else if line == ">>>" {
                fenced = false;
            } else if fenced {
                continue;
            } else if let Some(stamp) = STAMP.find(line) {
                out.push((None, stamp.as_str().into()));
                continuing = false;
            } else if is_deleted_line(line) {
                continuing = false;
            } else if let Some(head) = MESSAGE.find(line) {
                let text = REPLY_REF
                    .replace_all(&line[head.end()..], "")
                    .replace(" 〔@你〕", "")
                    .replacen(" 〔dsowner〕", "", 1);
                let sid = head.as_str().trim_matches(['#', ' ']).parse().ok();
                out.push((sid, text.replace(EDITED_MARK, "")));
                continuing = true;
            } else if continuing && line.starts_with("  ") {
                let text = line
                    .trim_matches(is_space)
                    .replace(" 〔@你〕", "")
                    .replace(EDITED_MARK, "");
                if let Some((_, previous)) = out.last_mut() {
                    previous.push(' ');
                    previous.push_str(&text);
                }
            } else {
                continuing = false;
            }
        }
    }
    out
}
