//! 历史消息定位、删除与编辑。只解析资料围栏外由渲染器写入的消息编号。

use super::{neutralize, tokens, untokens};
use crate::models::DocSource;
use crate::prompts::{EDIT_NOTE, MESSAGE_DELETED};
use crate::textutil::one_line;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static HEAD_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^#\d+ (.+?)(?: 〔bot〕| 〔dsowner〕)?(?: ↪(?:你|#\d+|\(更早的消息\)))?：").unwrap()
});

pub fn deleted_line(sid: i32, name: Option<&str>, old_line: &str) -> String {
    let shown = if let Some(name) = name.filter(|n| !n.is_empty()) {
        neutralize(&one_line(name, 32))
    } else {
        HEAD_NAME
            .captures(old_line)
            .map_or_else(|| "某人".into(), |caps| caps[1].into())
    };
    format!("#{sid} {shown}：{MESSAGE_DELETED}")
}

pub fn is_deleted_line(line: &str) -> bool {
    line.starts_with('#')
        && line
            .strip_suffix(MESSAGE_DELETED)
            .is_some_and(|s| s.ends_with('：'))
}

fn continuation_end(parts: &[Value], start: usize) -> usize {
    let mut end = start + 1;
    while parts
        .get(end)
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("  "))
    {
        end += 1;
    }
    end
}

fn find_message(parts: &[Value], sid: i32) -> Option<usize> {
    let head = format!("#{sid} ");
    let mut fence = false;
    for (i, value) in parts.iter().enumerate() {
        let Some(line) = value.as_str() else { continue };
        if fence {
            fence = line != ">>>";
        } else if line == "<<<" {
            fence = true;
        } else if line.starts_with(&head) {
            return Some(i);
        }
    }
    None
}

pub fn message_line(content: &Value, sid: i32) -> Option<String> {
    let parts = tokens(content);
    let index = find_message(&parts, sid)?;
    parts[index].as_str().map(str::to_owned)
}

pub fn message_block(content: &Value, sid: i32) -> Option<Vec<String>> {
    let parts = tokens(content);
    let index = find_message(&parts, sid)?;
    Some(
        parts[index..continuation_end(&parts, index)]
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

// 只在一组图片之后找到了所属消息的结束标记，才可以一起删除这些图片。
fn skip_images(parts: &[Value], start: usize, owned: impl FnOnce(&str) -> bool) -> usize {
    let mut after = start;
    while parts.get(after).is_some_and(|v| !v.is_string()) {
        after += 1;
    }
    if after > start && parts.get(after).and_then(Value::as_str).is_some_and(owned) {
        after + 1
    } else {
        start
    }
}

/// 改写一条消息。没有变化时返回原内容，避免仅为调整内容块排版而改写前缀。
pub fn rewrite_message(
    content: &Value,
    sid: i32,
    lines: Option<&[String]>,
    drop_images: bool,
    drop_docs: bool,
    drop_notes: bool,
) -> (Value, bool) {
    rewrite_selected(
        content,
        sid,
        lines,
        drop_images,
        |_, _| drop_docs,
        drop_notes,
    )
}

pub(crate) fn rewrite_selected(
    content: &Value,
    sid: i32,
    lines: Option<&[String]>,
    drop_images: bool,
    mut drop_doc: impl FnMut(DocSource, &str) -> bool,
    drop_notes: bool,
) -> (Value, bool) {
    let mut parts = tokens(content);
    let head = format!("#{sid} ");
    let doc_heads = [format!("【#{sid} 的文件「"), format!("【#{sid} 的链接「")];
    let images_after = format!("（以上是 #{sid} 的图片）");
    let doc_after = format!("（以上是 #{sid} 的");
    let note_head = format!("（#{sid} ");
    let note_mark = EDIT_NOTE
        .split_once("{name}")
        .and_then(|(_, s)| s.split_once("{text}"))
        .expect("编辑提示包含姓名和消息占位符")
        .0;

    let mut out = Vec::with_capacity(parts.len());
    let mut changed = false;
    let mut i = 0;
    while i < parts.len() {
        let Some(tok) = parts[i].as_str() else {
            out.push(parts[i].take());
            i += 1;
            continue;
        };
        if tok == "<<<" {
            while i < parts.len() {
                let part = parts[i].take();
                let end = part == ">>>";
                out.push(part);
                i += 1;
                if end {
                    break;
                }
            }
        } else if tok.starts_with(&head) {
            let end = continuation_end(&parts, i);
            if let Some(new) = lines
                && !parts[i..end]
                    .iter()
                    .map(Value::as_str)
                    .eq(new.iter().map(|s| Some(s.as_str())))
            {
                out.extend(new.iter().cloned().map(Value::String));
                changed = true;
            } else {
                out.extend(parts[i..end].iter_mut().map(Value::take));
            }
            i = if drop_images {
                skip_images(&parts, end, |s| s == images_after)
            } else {
                end
            };
            changed |= i != end;
        } else if drop_notes && tok.starts_with(&note_head) && tok.contains(note_mark) {
            changed = true;
            i += 1;
        } else if tok
            .strip_prefix(&doc_heads[0])
            .is_some_and(|name| drop_doc(DocSource::File, name))
            || tok
                .strip_prefix(&doc_heads[1])
                .is_some_and(|name| drop_doc(DocSource::Link, name))
        {
            changed = true;
            i += 1;
            if parts.get(i).is_some_and(|v| v == "<<<") {
                while i < parts.len() && parts[i] != ">>>" {
                    i += 1;
                }
                i = (i + 1).min(parts.len());
            }
            i = skip_images(&parts, i, |s| s.starts_with(&doc_after));
        } else {
            out.push(parts[i].take());
            i += 1;
        }
    }
    if changed {
        (untokens(out), true)
    } else {
        (content.clone(), false)
    }
}
