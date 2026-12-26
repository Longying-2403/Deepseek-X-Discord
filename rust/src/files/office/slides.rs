//! PPT：按放映顺序，一页一页读里面的文字。
use super::{Broken, Package, RELATIONS, Result, cut, last_page, parse, tidy};
use roxmltree::Node;
use serde_json::{Value, json};

const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";

pub(super) fn read(package: &mut Package, max_chars: usize) -> Result<Value> {
    let slides = order(package)?;
    let total = slides.len();
    if total == 0 {
        return Ok(json!({"error":"不是有效的 PPT 文件"}));
    }
    let (mut parts, mut used, mut done) = (Vec::new(), 0, 0);
    for (number, name) in (1..).zip(&slides) {
        if used >= max_chars {
            break;
        }
        done = number;
        let Some(text) = package.text(name)? else {
            continue;
        };
        let page = parse(&text)?;
        let lines = page.descendants().filter(|n| n.has_tag_name((A, "p")));
        let lines: Vec<_> = lines
            .map(paragraph)
            .filter(|line| !line.is_empty())
            .collect();
        if !lines.is_empty() {
            let part = format!("[第 {number} 页]\n{}", lines.join("\n"));
            used += part.chars().count() + 2;
            parts.push(part);
        }
    }
    let mut detail = format!("共 {total} 页");
    if parts.is_empty() {
        detail += "，里面没有文字（可能只有图片）";
        return Ok(json!({"kind":"PPT","detail":detail}));
    }
    let text = tidy(&parts.join("\n\n"));
    let body = cut(&text, max_chars);
    if body.len() < text.len() {
        done = last_page(body);
    }
    let truncated = body.len() < text.len() || done < total;
    if truncated {
        detail += &format!("，只读到第 {done} 页");
    }
    Ok(json!({"kind":"PPT","text":body,"detail":detail,"truncated":truncated}))
}

/// 每一页是哪个文件，按放映顺序。
fn order(package: &mut Package) -> Result<Vec<String>> {
    let main = "ppt/presentation.xml";
    let listed = |package: &mut Package| {
        let Some(text) = package.text(main)? else {
            return Ok(Vec::new());
        };
        let files = package.relations(main)?;
        let show = parse(&text)?;
        let pages = show
            .descendants()
            .filter(|n| n.tag_name().name() == "sldId");
        let ids = pages.filter_map(|n| n.attribute((RELATIONS, "id")));
        Ok(ids.filter_map(|id| files.get(id).cloned()).collect())
    };
    match listed(package) {
        Ok(names) if names.is_empty() => (),
        Err(Broken::Invalid) => (),
        other => return other,
    }
    // 顺序表坏了，照文件名里的编号排
    let mut found: Vec<_> = (package.0.file_names())
        .filter_map(|name| {
            let name = name.ok()?;
            let number = name
                .strip_prefix("ppt/slides/slide")?
                .strip_suffix(".xml")?;
            Some((number.parse::<u32>().ok()?, name.into_owned()))
        })
        .collect();
    found.sort();
    Ok(found.into_iter().map(|(_, name)| name).collect())
}

fn paragraph(node: Node) -> String {
    let mut line = String::new();
    for part in node
        .children()
        .filter(|n| n.tag_name().namespace() == Some(A))
    {
        match part.tag_name().name() {
            "r" | "fld" => {
                let text = part.children().find(|n| n.has_tag_name((A, "t")));
                line += text.and_then(|t| t.text()).unwrap_or_default();
            }
            // 段落里的软换行
            "br" => line.push('\n'),
            _ => (),
        }
    }
    line.trim().to_owned()
}
