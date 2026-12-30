//! 文件、链接与工具结果的多模态内容块。

use super::round::{hint, neutralize};
use crate::models::{DocBlock, DocSource};
use crate::prompts::{GALLERY_FOOT, GALLERY_HEAD, format_prompt};
use crate::textutil::{is_space, one_line, truncate};
use serde_json::{Value, json};

pub fn render_doc(block: &DocBlock) -> (Vec<String>, &[String]) {
    let result = &block.result;
    let (source, verb) = match block.source {
        DocSource::File => ("文件", "读不了"),
        DocSource::Link => ("链接", "打不开"),
    };
    let name = neutralize(&one_line(&block.filename, 60));
    let head = format!("【{} 的{source}「{name}」", block.label);
    if !result.error.is_empty() {
        let error = neutralize(&one_line(&result.error, 200));
        return (vec![format!("{head}· {verb}：{error}】")], &[]);
    }
    let mut info = result.kind.clone();
    if !result.detail.is_empty() {
        info.push('，');
        info.push_str(&result.detail);
    }
    let info = neutralize(&one_line(&info, 300));
    let mut lines = vec![if info.is_empty() {
        format!("{head}】")
    } else {
        format!("{head}· {info}】")
    }];
    if !result.text.is_empty() {
        lines.extend(["<<<".into(), neutralize(&result.text), ">>>".into()]);
    }
    (lines, &result.images)
}

/// 遇到图片才把文字切成内容块，保留图片与所属消息的相对位置。
pub(super) struct Builder {
    pub(super) lines: Vec<String>,
    parts: Vec<Value>,
}

impl Builder {
    pub(super) fn new(header: Option<String>) -> Self {
        Self {
            lines: header.filter(|s| !s.is_empty()).into_iter().collect(),
            parts: Vec::new(),
        }
    }

    fn flush_text(&mut self) {
        self.parts
            .push(json!({"type": "text", "text": self.lines.join("\n")}));
        self.lines.clear();
    }

    pub(super) fn images<'a>(
        &mut self,
        uris: impl Iterator<Item = (&'a str, &'a str)>,
        after: Option<String>,
    ) {
        let mut uris = uris.peekable();
        if uris.peek().is_none() {
            return;
        }
        self.flush_text();
        for (url, detail) in uris {
            self.parts
                .push(json!({"type":"image_url","image_url":{"url":url,"detail":detail}}));
        }
        self.lines.extend(after);
    }

    pub(super) fn docs(&mut self, blocks: &[DocBlock]) {
        for block in blocks {
            let (lines, uris) = render_doc(block);
            self.lines.extend(lines);
            if !uris.is_empty() {
                let name = neutralize(&one_line(&block.filename, 60));
                let after = match block.source {
                    DocSource::Link => format!("（以上是 {} 的链接「{name}」里的图）", block.label),
                    DocSource::File => format!("（以上是 {} 的文件「{name}」的页面）", block.label),
                };
                self.images(uris.iter().map(|u| (u.as_str(), "auto")), Some(after));
            }
        }
    }

    fn gallery(&mut self, gallery: &Gallery) {
        let query = neutralize(&one_line(&gallery.query, 60));
        let count = gallery.items.len().to_string();
        self.lines.extend([
            format_prompt(GALLERY_HEAD, &[("query", &query), ("count", &count)]),
            "<<<".into(),
        ]);
        for (i, (caption, uri)) in gallery.items.iter().enumerate() {
            let caption = neutralize(&one_line(caption, 160));
            let caption = if caption.is_empty() {
                "（没有说明）"
            } else {
                &caption
            };
            self.lines.push(format!("图{}：{caption}", i + 1));
            self.images(std::iter::once((uri.as_str(), "low")), None);
        }
        self.lines.extend([">>>".into(), GALLERY_FOOT.into()]);
    }

    pub(super) fn finish(mut self) -> Value {
        if self.parts.is_empty() {
            return Value::String(self.lines.join("\n"));
        }
        self.flush_text();
        Value::Array(self.parts)
    }
}

/// 要认的服务器表情：编号和名字，后面跟着图。
pub fn render_emojis<'a>(emojis: impl Iterator<Item = (&'a str, &'a str)>) -> Value {
    let mut out = Builder::new(None);
    for (i, (name, uri)) in emojis.enumerate() {
        out.lines.push(format!("{}. :{name}:", i + 1));
        out.images(std::iter::once((uri, "low")), None);
    }
    Value::Array(out.parts)
}

pub struct Gallery {
    pub query: String,
    /// 说明、缩略图的 data URI。
    pub items: Vec<(String, String)>,
}

pub struct ToolOptions<'a> {
    pub targets: &'a [i32],
    pub files: bool,
    pub header: Option<&'a str>,
    pub gallery: Option<&'a Gallery>,
    pub kind: &'a str,
    pub hint: Option<&'a str>,
}

impl Default for ToolOptions<'_> {
    fn default() -> Self {
        Self {
            targets: &[],
            files: true,
            header: None,
            gallery: None,
            kind: "mention",
            hint: None,
        }
    }
}

pub fn render_read_result(blocks: &[DocBlock], notes: &[String], targets: &[i32]) -> Value {
    render_tool_result(
        blocks,
        notes,
        &[],
        &[],
        &ToolOptions {
            targets,
            ..Default::default()
        },
    )
}

pub fn render_tool_result(
    blocks: &[DocBlock],
    file_notes: &[String],
    sections: &[String],
    notes: &[String],
    opts: &ToolOptions<'_>,
) -> Value {
    let header = opts.header.or(opts.files.then_some("（你要看的文件：）"));
    let mut out = Builder::new(header.map(str::to_owned));
    out.docs(blocks);
    out.lines.extend_from_slice(file_notes);
    out.lines.extend_from_slice(sections);
    if let Some(gallery) = opts.gallery
        && !gallery.items.is_empty()
    {
        out.gallery(gallery);
    }
    out.lines.extend_from_slice(notes);
    out.lines.push(
        opts.hint
            .map_or_else(|| hint(opts.kind, opts.targets, false), str::to_owned),
    );
    out.finish()
}

pub fn render_search(
    query: &str,
    summary: &str,
    sources: &[(String, String)],
    max_chars: usize,
) -> String {
    let query = neutralize(&one_line(query, 80));
    let summary = neutralize(&truncate(summary.trim_matches(is_space), max_chars));
    let mut result = format!("（你搜了「{query}」：）\n<<<\n{summary}\n>>>");
    if !sources.is_empty() {
        let sources = sources
            .iter()
            .map(|(title, url)| {
                format!(
                    "{} {}",
                    neutralize(&one_line(title, 60)),
                    neutralize(&one_line(url, 300))
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        result.push_str("\n来源：");
        result.push_str(&sources);
    }
    result
}

pub fn render_recall(
    channel: &str,
    summary: Option<&str>,
    lines: &[String],
    about: Option<&str>,
) -> String {
    let mut head = format!("（你翻了 {} 的记录", neutralize(&one_line(channel, 90)));
    if let Some(topic) = about.filter(|s| !s.is_empty()) {
        head.push_str(&format!("，找的是「{}」", neutralize(&one_line(topic, 40))));
    }
    head.push_str("：）");
    let mut out = vec![head, "<<<".into()];
    if let Some(summary) = summary.filter(|s| !s.is_empty()) {
        out.push(format!(
            "更早的摘要：{}",
            neutralize(summary.trim_matches(is_space))
        ));
    }
    if lines.is_empty() {
        out.push("（没找到相关的内容）".into());
    } else {
        out.extend(lines.iter().map(|s| neutralize(s)));
    }
    out.push(">>>".into());
    out.join("\n")
}
