//! Word 文档：段落、列表、表格和文本框，从上到下读。
use super::{Package, Result, cut, parse, tidy};
use roxmltree::Node;
use serde_json::{Value, json};

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
/// 新功能在旧版 Word 里的替代写法：同一份内容存两遍，Choice 和 Fallback，只读前一份。
const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

pub(super) fn read(package: &mut Package, max_chars: usize) -> Result<Value> {
    let main = package.main_part("word/document.xml");
    let text = package.text(&main)?.unwrap_or_default();
    let doc = if text.is_empty() {
        None
    } else {
        Some(parse(&text)?)
    };
    let Some(body) = doc
        .as_ref()
        .and_then(|d| child(d.root_element(), W, "body"))
    else {
        return Ok(json!({"error":"不是有效的 Word 文件"}));
    };
    let mut lines = Vec::new();
    block(body, &mut lines);
    let text = tidy(&lines.join("\n"));
    if text.is_empty() {
        return Ok(json!({"kind":"Word 文档","detail":"里面没有文字（可能只有图片）"}));
    }
    let body = cut(&text, max_chars);
    let truncated = body.len() < text.len();
    let detail = if truncated {
        let (read, total) = (body.chars().count(), text.chars().count());
        format!("只读了前 {read} 字（全文约 {total} 字）")
    } else {
        String::new()
    };
    Ok(json!({"kind":"Word 文档","text":body,"detail":detail,"truncated":truncated}))
}

fn child<'a, 'i>(node: Node<'a, 'i>, space: &str, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|n| n.has_tag_name((space, name)))
}

/// 一段连续的内容，段落和表格一行一行加进 lines。
fn block(container: Node, lines: &mut Vec<String>) {
    for node in container.children().filter(Node::is_element) {
        if node.has_tag_name((W, "p")) {
            paragraph(node, lines);
        } else if node.has_tag_name((W, "tbl")) {
            for row in inside(node, "tr") {
                let cells: Vec<_> = inside(row, "tc").into_iter().map(cell).collect();
                if cells.iter().any(|c| !c.is_empty()) {
                    lines.push(cells.join(" | "));
                }
            }
            lines.push(String::new());
        } else if let Some(inner) = wrapped(node) {
            block(inner, lines);
        }
    }
}

fn cell(node: Node) -> String {
    let mut lines = Vec::new();
    block(node, &mut lines);
    let lines = lines.iter().map(|line| line.trim());
    let lines: Vec<_> = lines.filter(|line| !line.is_empty()).collect();
    lines.join(" ")
}

/// 内容控件（sdt）、customXml 和兼容性包装，返回里面真正的内容。
fn wrapped<'a, 'i>(node: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    if node.has_tag_name((W, "sdt")) {
        child(node, W, "sdtContent")
    } else if node.has_tag_name((MC, "AlternateContent")) {
        child(node, MC, "Choice")
    } else {
        node.has_tag_name((W, "customXml")).then_some(node)
    }
}

/// 表格里的行、行里的单元格，穿过各种包装。
fn inside<'a, 'i>(container: Node<'a, 'i>, name: &str) -> Vec<Node<'a, 'i>> {
    let mut found = Vec::new();
    for node in container.children().filter(Node::is_element) {
        if node.has_tag_name((W, name)) {
            found.push(node);
        } else if let Some(inner) = wrapped(node) {
            found.extend(inside(inner, name));
        }
    }
    found
}

/// 一个段落是一行，里面的文本框各自成行，跟在后面。
fn paragraph(node: Node, lines: &mut Vec<String>) {
    let (mut text, mut boxes) = (String::new(), Vec::new());
    runs(node, &mut text, &mut boxes);
    let mark = child(node, W, "pPr").filter(|_| !text.trim().is_empty());
    let mark = mark.map_or("", |properties| {
        let style = child(properties, W, "pStyle").and_then(|s| s.attribute((W, "val")));
        let style = style.unwrap_or_default().to_lowercase();
        if style.starts_with("heading") || style.starts_with("title") {
            "## "
        } else if child(properties, W, "numPr").is_some() || style.contains("list") {
            "• "
        } else {
            ""
        }
    });
    lines.push(format!("{mark}{text}"));
    lines.append(&mut boxes);
}

fn runs(container: Node, text: &mut String, boxes: &mut Vec<String>) {
    for node in container.children().filter(Node::is_element) {
        let word = node.tag_name().namespace() == Some(W);
        match node.tag_name().name() {
            "Fallback" if node.has_tag_name((MC, "Fallback")) => (),
            "t" if word => text.push_str(node.text().unwrap_or_default()),
            "tab" if word => text.push('\t'),
            "br" | "cr" if word => text.push('\n'),
            "txbxContent" if word => block(node, boxes),
            _ => runs(node, text, boxes),
        }
    }
}
