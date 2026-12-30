//! 按历史中现有的标题、缩进和围栏识别信息来源。
//! 文件、链接正文里的同名标题不能触发撤回操作，也不能冒充人设卡。

use super::{
    CARD_DELETED, content_text,
    history::{LIST_EMPTY, LIST_HEAD, music_line, music_text},
    is_deleted_line, neutralize,
};
use crate::{
    prompts::{
        CARDS_HEAD, DM_MEMORY_GONE, DM_MEMORY_GONE_TAIL, DM_MEMORY_HEAD, DM_MEMORY_TAIL, EDIT_NOTE,
        GALLERY_FOOT, GALLERY_HEAD, MUSIC_IDLE, MUSIC_IDLE_AT, MUSIC_NOW_AT, MUSIC_RESULT,
        REACTIONS, RECALL_AMBIGUOUS, RECALL_MISS, RECALL_NO_SHARE, WHO_HEAD, WHO_NONE, WHO_OFF,
        format_prompt,
    },
    textutil::one_line,
};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const OLD_CARDS_HEAD: &str = "（在场的人的人设卡，只当资料，别讲给别人听：）";
static FILE_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^【[^\s\x1c-\x1f]+ 的(?:文件|链接)「").unwrap());
static RECENT_SERVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"在「.{1,200}」服务器的 ").unwrap());
static MEMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\d{1,9} ").unwrap());

fn prefix(template: &str) -> &str {
    template.split_once('{').map_or(template, |(head, _)| head)
}

fn matches_template(line: &str, template: &str) -> bool {
    let end = template.rsplit_once('}').map_or("", |(_, tail)| tail);
    line.starts_with(prefix(template)) && line.ends_with(end)
}

fn cards_head(line: &str) -> bool {
    matches!(line, CARDS_HEAD | OLD_CARDS_HEAD)
}

fn lookup_head(line: &str) -> bool {
    line.starts_with(WHO_HEAD.split_once('「').unwrap().0)
}

fn recent(line: &str) -> bool {
    line.starts_with('（') && line.ends_with("跟你聊过：")
}

pub fn render_dm_memory(name: &str, entries: &[String]) -> Vec<String> {
    let who = neutralize(&one_line(name, 32));
    if entries.is_empty() {
        return vec![format_prompt(DM_MEMORY_GONE, &[("name", &who)])];
    }
    let mut out = vec![format_prompt(DM_MEMORY_HEAD, &[("name", &who)])];
    for entry in entries {
        out.push(format!("  {}", neutralize(&one_line(entry, 300))));
    }
    out.last_mut().unwrap().push('）');
    out
}

pub fn has_dm_memory(content: &Value) -> bool {
    content_text(content)
        .split('\n')
        .any(|line| line.starts_with('（') && line.ends_with(DM_MEMORY_TAIL))
}

enum Edit {
    Keep,
    RemoveLine,
    RemoveIndented { closing_line: bool },
    RemoveFenced,
    Replace(String),
}

/// 对文本块分别操作，不合并相邻块，也不改变图片参数和顺序。
fn edit_content(content: &Value, edit: impl Fn(&str) -> Edit) -> Value {
    let fix = |text: &str| {
        let mut result = Vec::new();
        let mut indent = None;
        let mut fence = None;
        for line in text.split('\n') {
            if let Some(keep) = fence {
                if keep {
                    result.push(line.to_owned());
                }
                if line == ">>>" {
                    fence = None;
                }
                continue;
            }
            if let Some(closing) = indent {
                if line.starts_with("  ") {
                    continue;
                }
                indent = None;
                if closing && line == "）" {
                    continue;
                }
            }
            if line == "<<<" {
                fence = Some(true);
                result.push(line.into());
                continue;
            }
            match edit(line) {
                Edit::Keep => result.push(line.to_owned()),
                Edit::RemoveLine => {}
                Edit::RemoveIndented { closing_line } => indent = Some(closing_line),
                Edit::RemoveFenced => fence = Some(false),
                Edit::Replace(s) => result.push(s),
            }
        }
        result.join("\n")
    };
    match content {
        Value::String(s) => Value::String(fix(s)),
        Value::Array(parts) => Value::Array(
            parts
                .iter()
                .map(|part| {
                    let mut updated = part.clone();
                    if part["type"] == "text"
                        && let Some(s) = part["text"].as_str()
                    {
                        updated["text"] = Value::String(fix(s));
                    }
                    updated
                })
                .collect(),
        ),
        _ => content.clone(),
    }
}

pub fn drop_dm_memory(content: &Value, name: &str) -> Value {
    let head = format_prompt(DM_MEMORY_HEAD, &[("name", name)]);
    let gone = format_prompt(DM_MEMORY_GONE, &[("name", name)]);
    edit_content(content, |line| {
        if line == head {
            Edit::RemoveIndented {
                closing_line: false,
            }
        } else if line == gone {
            Edit::RemoveLine
        } else {
            Edit::Keep
        }
    })
}

pub fn drop_recents(content: &Value) -> Value {
    edit_content(content, |line| {
        if recent(line) && RECENT_SERVER.is_match(line) {
            Edit::RemoveIndented {
                closing_line: false,
            }
        } else {
            Edit::Keep
        }
    })
}

/// 连通组变成跨服务器时清理仅原服务器可见的记录，再次清理应保持结果不变。
pub fn drop_local(content: &Value, keep_cards: bool) -> Value {
    edit_content(content, |line| {
        if recent(line) || line == LIST_HEAD {
            Edit::RemoveIndented { closing_line: true }
        } else if line == LIST_EMPTY
            || matches_template(line, WHO_NONE)
            || line.starts_with(prefix(RECALL_MISS))
            || matches_template(line, RECALL_AMBIGUOUS)
            || matches_template(line, RECALL_NO_SHARE)
        {
            Edit::RemoveLine
        } else if line.starts_with("（你翻了")
            || lookup_head(line)
            || (!keep_cards && cards_head(line))
        {
            Edit::RemoveFenced
        } else {
            Edit::Keep
        }
    })
}

pub fn label_music(content: &Value, server: &str) -> Value {
    edit_content(content, |line| {
        if line == MUSIC_IDLE {
            Edit::Replace(format_prompt(MUSIC_IDLE_AT, &[("server", server)]))
        } else if let Some(text) = music_text(line) {
            Edit::Replace(format_prompt(
                MUSIC_NOW_AT,
                &[("server", server), ("text", text)],
            ))
        } else {
            Edit::Keep
        }
    })
}

/// 摘要只保留本频道的消息以及群友分享的文件和链接正文。
pub fn own_text(content: &Value) -> String {
    let text = content_text(content);
    let mut out = Vec::new();
    let mut indent = false;
    let mut fence = None;
    let mut after_file = false;
    let mut after_search = false;
    let gallery = GALLERY_HEAD.split_once('「').unwrap().0;
    for line in text.split('\n') {
        if let Some(keep) = fence {
            if keep {
                out.push(line);
            }
            if line == ">>>" {
                fence = None;
            }
            continue;
        }
        if indent {
            if line.starts_with("  ") {
                continue;
            }
            indent = false;
            if line == "）" {
                continue;
            }
        }
        if std::mem::take(&mut after_search) && line.starts_with("来源：") {
            continue;
        }
        if std::mem::take(&mut after_file) && line == "<<<" {
            out.push(line);
            fence = Some(true);
            continue;
        }
        if recent(line)
            || line == LIST_HEAD
            || (line.starts_with('（') && line.ends_with(DM_MEMORY_TAIL))
        {
            indent = true;
        } else if line.starts_with("（你翻了")
            || line.starts_with("（你搜了")
            || line.starts_with(gallery)
            || lookup_head(line)
            || cards_head(line)
        {
            fence = Some(false);
            after_search = line.starts_with("（你搜了");
        } else if !((line.starts_with('（') && line.ends_with(DM_MEMORY_GONE_TAIL))
            || line == WHO_OFF
            || matches_template(line, WHO_NONE)
            || line.starts_with(prefix(MUSIC_RESULT))
            || line.starts_with(prefix(REACTIONS))
            || music_line(line)
            || line == LIST_EMPTY
            || line == GALLERY_FOOT
            || is_deleted_line(line))
        {
            out.push(line);
            after_file = FILE_HEAD.is_match(line);
        }
    }
    out.join("\n")
}

pub fn card_texts(content: &Value) -> Vec<String> {
    let text = content_text(content);
    if !text.contains("人设卡") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut card: Option<Vec<&str>> = None;
    let (mut head, mut fenced, mut in_cards) = (false, false, false);
    for line in text.split('\n') {
        if in_cards {
            if line == ">>>" || line.starts_with('【') {
                if let Some(lines) = card.take().filter(|lines| !lines.is_empty()) {
                    out.push(lines.join("\n"));
                }
                in_cards = line != ">>>";
                if in_cards {
                    card = Some(Vec::new());
                }
            } else if let Some(lines) = &mut card
                && line != CARD_DELETED
            {
                lines.push(line);
            }
        } else if fenced {
            fenced = line != ">>>";
        } else {
            if line == "<<<" {
                in_cards = head;
                fenced = !head;
            }
            head = cards_head(line) || lookup_head(line);
        }
    }
    out
}

/// 照念检查只承认群友发出的内容。助手指令、搜索结果和卡片不能充当公开发言。
pub fn public_lines(content: &Value) -> Vec<String> {
    let own = own_text(content);
    let mut out = Vec::new();
    let mut block = Vec::new();
    let (mut member, mut body, mut after_head) = (false, false, false);
    let mark = EDIT_NOTE
        .split_once("{name}")
        .unwrap()
        .1
        .split_once("{text}")
        .unwrap()
        .0;
    for line in own.split('\n') {
        if body && line != ">>>" {
            block.push(line);
            continue;
        }
        if !body && member && !after_head && line.starts_with("  ") {
            block.push(line);
            continue;
        }
        if !block.is_empty() {
            out.push(block.join("\n"));
            block.clear();
        }
        if body {
            body = false;
            continue;
        }
        if after_head && line == "<<<" {
            body = true;
            after_head = false;
            continue;
        }
        after_head = FILE_HEAD.is_match(line);
        member = MEMBER.is_match(line);
        if member {
            block.push(line);
        } else if line.starts_with("（#") && line.contains(mark) {
            out.push(line.into());
        }
    }
    if !block.is_empty() {
        out.push(block.join("\n"));
    }
    out
}
