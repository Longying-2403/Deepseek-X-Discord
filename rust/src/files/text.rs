//! 文本和代码文件。只在子进程里运行。
use super::charset;
use crate::textutil::is_space;
use regex::Regex;
use serde_json::{Value, json};
use std::{borrow::Cow, sync::LazyLock};

/// 读出文字，返回 FileText 的各项。
pub(super) fn read(raw: &[u8], notebook: bool, max_chars: usize) -> Value {
    let Some(mut text) = charset::decode(raw) else {
        return json!({"error":"不是文本文件，这种格式读不了"});
    };
    if notebook && let Some(cells) = cells(&text) {
        text = cells;
    }
    // 开头一大段空白不算内容，也别占了下面那个窗口
    let text = text.trim_start_matches(is_space);
    // 只整理会用到的那一段
    let window = max_chars.saturating_mul(2).saturating_add(10_000);
    let end = text.char_indices().nth(window).map(|(i, _)| i);
    let work = tidy(&text[..end.unwrap_or(text.len())]);
    if work.is_empty() {
        return json!({"kind":"文本","detail":"是空文件"});
    }
    let body = cut(&work, max_chars);
    let truncated = end.is_some() || body.len() < work.len();
    let detail = if truncated {
        let (read, total) = (body.chars().count(), text.chars().count());
        format!("只读了前 {read} 字（全文约 {total} 字）")
    } else {
        String::new()
    };
    json!({"kind":"文本","text":body,"detail":detail,"truncated":truncated})
}

/// 正文里最后一个“[第 N 页]”是第几页，一个都没有时算第 1 页。
pub(super) fn last_page(body: &str) -> usize {
    let marks = body.lines().rev().filter_map(|line| {
        let number = line.strip_prefix("[第 ")?.strip_suffix(" 页]")?;
        number.parse().ok()
    });
    marks.into_iter().next().unwrap_or(1)
}

/// 统一换行，去掉行尾空白，合并多余的空行。
pub(super) fn tidy(text: &str) -> String {
    static GAPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.replace('\0', "");
    let lines: Vec<_> = text
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    GAPS.replace_all(&lines.join("\n"), "\n\n")
        .trim_matches(is_space)
        .to_owned()
}

/// 截到 max_chars 个字，尽量截在换行处。
pub(super) fn cut(text: &str, max_chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text;
    };
    let head = &text[..end];
    let line = head.rfind('\n').filter(|&i| {
        // 为了截在换行处，最多少读一成
        head[..i].chars().count() * 10 > max_chars * 9
    });
    line.map_or(head, |i| &head[..i]).trim_end_matches(is_space)
}

/// Jupyter 笔记本：只要单元格的代码和文字，不要输出（输出里常有大段 base64 图片）。不像笔记本的返回 None，当普通文本读。
fn cells(text: &str) -> Option<String> {
    let book: Value = serde_json::from_str(text).ok()?;
    let plain = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let cells = book.get("cells")?.as_array()?;
    let cells = cells.iter().filter(|cell| cell.is_object()).map(|cell| {
        let kind = cell["cell_type"].as_str().map_or("cell".into(), Cow::from);
        let source = match &cell["source"] {
            Value::Array(lines) => lines.iter().map(plain).collect(),
            other => plain(other),
        };
        format!("[{kind}]\n{source}")
    });
    Some(cells.collect::<Vec<_>>().join("\n\n"))
}
