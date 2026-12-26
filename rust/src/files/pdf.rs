//! PDF：读文字，标出页码。文字很少的（扫描件、文字转成了图形的）再把前几页画成图。只在子进程里运行。
mod letters;
mod pages;
#[cfg(test)]
mod tests;

use super::text::{cut, last_page, tidy};
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};

const MAX_PAGES: usize = 300;
/// 附上前几页的图，每张最长边多少像素。
const VIEWED: usize = 3;
const SIDE: u32 = 1400;

pub(super) fn read(raw: Vec<u8>, max_chars: usize) -> Value {
    let pdf = match Pdf::new(raw) {
        Ok(pdf) => pdf,
        // 只限制了打印、复制的，用空密码就能打开，不会走到这里
        Err(LoadPdfError::Decryption(_)) => return json!({"error":"PDF 有打开密码，读不了"}),
        Err(_) => return json!({"error":"PDF 损坏了，打不开"}),
    };
    let total = pdf.pages().len();
    if total == 0 {
        return json!({"error":"是空的 PDF"});
    }

    let mut reader = letters::Reader::default();
    let (mut parts, mut used, mut letters, mut done) = (Vec::new(), 0, 0, 0);
    for (number, page) in (1..).zip(pdf.pages().iter().take(MAX_PAGES)) {
        if used >= max_chars {
            break;
        }
        done = number;
        // 有一页坏了，别的页照样读
        let read = AssertUnwindSafe(|| reader.page(page));
        let text = tidy(&catch_unwind(read).unwrap_or_default());
        if !text.is_empty() {
            letters += text.chars().filter(|c| !c.is_whitespace()).count();
            let part = format!("[第 {number} 页]\n{text}");
            used += part.chars().count() + 2;
            parts.push(part);
        }
    }

    let text = parts.join("\n\n");
    let body = cut(&text, max_chars);
    let mut detail = format!("共 {total} 页");
    if body.len() < text.len() {
        done = last_page(body);
    }
    let truncated = body.len() < text.len() || done < total;
    if truncated && !body.is_empty() {
        detail += &format!("，文字只读到第 {done} 页");
    }
    let mut images = Vec::new();
    let few = letters < 20 * done.clamp(1, 3);
    if few || reader.unknown > letters {
        images = pages::previews(&pdf, VIEWED, SIDE);
        if images.is_empty() && body.is_empty() {
            return json!({"error":format!("PDF（共 {total} 页）里没有能读的文字")});
        }
        if !images.is_empty() {
            let (n, why) = (
                images.len(),
                if few {
                    "文字很少（可能是扫描件）"
                } else {
                    "有很多字认不出来"
                },
            );
            detail += &format!("，{why}，附上前 {n} 页的图");
        }
    }
    json!({"kind":"PDF","text":body,"detail":detail,"images":images,"truncated":truncated})
}
