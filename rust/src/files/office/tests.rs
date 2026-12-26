//! 三份真的文档，加上现场拼的几种怪文件。
use super::read;
use serde_json::{Value, json};
use std::io::{Cursor, Write};
use zip::{ZipWriter, write::SimpleFileOptions};

const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#;

/// 把几个文件装进 zip。
fn package(files: &[(&str, String)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in files {
        let options = SimpleFileOptions::default();
        zip.start_file(*name, options).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}
fn word(body: &str) -> Vec<u8> {
    let text = format!("<w:document {W}><w:body>{body}</w:body></w:document>");
    package(&[("word/document.xml", text)])
}
fn text(raw: &[u8], kind: &str) -> String {
    let got = read(raw, kind, 20_000);
    got["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{got}"))
        .into()
}
fn error(reason: &str) -> Value {
    json!({ "error": reason })
}

#[test]
fn documents_made_by_other_programs() {
    let raw = include_bytes!("../../../tests/fixtures/word.docx");
    assert_eq!(
        read(raw, "docx", 20_000),
        json!({"kind":"Word 文档","detail":"","truncated":false,
            "text":"## 周报\n本周完成：登录页。\n• 跟进合同\n项目 | 进度\n登录页 | 90%"})
    );
    let raw = include_bytes!("../../../tests/fixtures/sheet.xlsx");
    assert_eq!(
        read(raw, "xlsx", 20_000),
        json!({"kind":"Excel 表格","detail":"共 2 个工作表","truncated":false,
            "text":"[工作表：开支]\n日期 | 项目 | 金额\n2026-10-01 | 火锅 | 268.5\n\
                2026-10-03 19:30 | 电影 | 120\nZ5=远处\n25.6%\n\n[工作表：备注]\nAA 制\n | TRUE"})
    );
    let raw = include_bytes!("../../../tests/fixtures/slides.pptx");
    assert_eq!(
        read(raw, "pptx", 20_000),
        json!({"kind":"PPT","detail":"共 2 页","truncated":false,
            "text":"[第 1 页]\n第一页\n要点一\n要点二\n\n[第 2 页]\nPrice:\nfree"})
    );
}

#[test]
fn broken_and_dangerous_files() {
    let damaged = error("文件损坏了，打不开");
    let malformed = error("文件损坏了或者格式不对，打不开");
    let locked = [super::OLE, &[0; 500]].concat();
    for (kind, main, empty) in [
        ("docx", "word/document.xml", "不是有效的 Word 文件"),
        ("xlsx", "xl/workbook.xml", "不是有效的 Excel 文件"),
        ("pptx", "ppt/presentation.xml", "不是有效的 PPT 文件"),
    ] {
        assert_eq!(read(b"not a zip", kind, 1000), damaged);
        assert_eq!(read(&package(&[]), kind, 1000), error(empty));
        let locked = read(&locked, kind, 1000);
        assert!(locked["error"].as_str().unwrap().contains("设了密码"));
        // 压缩后很小，解压后超大
        let bomb = package(&[(main, " ".repeat(super::MAX_XML as usize + 1))]);
        assert!(bomb.len() < 100_000);
        assert_eq!(read(&bomb, kind, 1000), error("文件里的内容太大了，读不了"));
    }
    let cut_off = package(&[("word/document.xml", "<w:document".into())]);
    assert_eq!(read(&cut_off, "docx", 1000), malformed);

    // 解压到一半出错
    let line = "<w:p><w:r><w:t>内容</w:t></w:r></w:p>";
    let lines: String = (0..3000)
        .map(|i| line.replace("内容", &i.to_string()))
        .collect();
    let mut raw = word(&lines);
    let name = u16::from_le_bytes([raw[26], raw[27]]) + u16::from_le_bytes([raw[28], raw[29]]);
    let start = 30 + usize::from(name);
    for byte in &mut raw[start + 2..start + 40] {
        *byte ^= 0x5a;
    }
    assert_eq!(read(&raw, "docx", 1000), damaged);
}

#[test]
fn word_text_boxes_wrappers_and_other_places() {
    let para = |text: &str| format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
    let boxed = |text: &str| {
        // 同一个文本框存了两份，给新旧两种 Word 看，只读一份
        let inside = format!("<w:txbxContent>{}</w:txbxContent>", para(text));
        format!(
            "<w:r><mc:AlternateContent><mc:Choice>{inside}</mc:Choice>\
             <mc:Fallback>{inside}</mc:Fallback></mc:AlternateContent></w:r>"
        )
    };
    let (zhang, hundred) = (para("张三"), para("100"));
    for (body, want) in [
        (
            format!("<w:p><w:r><w:t>正文</w:t></w:r>{}</w:p>", boxed("文本框里的话")),
            "正文\n文本框里的话",
        ),
        (
            format!(
                "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>格子</w:t></w:r>{}</w:p></w:tc>\
                 <w:tc>{}</w:tc></w:tr></w:tbl>",
                boxed("框里"),
                para("右边")
            ),
            "格子 框里 | 右边",
        ),
        (
            format!(
                "<w:tbl><w:tr><w:tc><w:customXml w:element='name'>{zhang}</w:customXml></w:tc>\
                 <w:tc>{hundred}</w:tc></w:tr></w:tbl>"
            ),
            "张三 | 100",
        ),
        (
            format!(
                "<w:tbl><w:tr><w:sdt><w:sdtContent><w:tc>{zhang}</w:tc></w:sdtContent></w:sdt>\
                 <w:tc>{hundred}</w:tc></w:tr></w:tbl>"
            ),
            "张三 | 100",
        ),
        (
            format!(
                "<w:tbl><w:tr><w:tc>{}</w:tc></w:tr><w:sdt><w:sdtContent>\
                 <w:tr><w:tc>{zhang}</w:tc></w:tr></w:sdtContent></w:sdt></w:tbl>",
                para("姓名")
            ),
            "姓名\n张三",
        ),
        (
            format!("<w:customXml w:element='x'>{}</w:customXml>", para("正文")),
            "正文",
        ),
        // 制表符、换行，和转义过的字
        (
            "<w:p><w:r><w:t>甲</w:t><w:tab/><w:t>乙</w:t><w:br/><w:t>&lt;丙 &amp; 丁&gt;</w:t></w:r></w:p>".into(),
            "甲\t乙\n<丙 & 丁>",
        ),
    ] {
        assert_eq!(text(&word(&body), "docx"), want);
    }

    // 主体不在老地方，以 _rels/.rels 为准
    let relations = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="/word/./document2.xml"/></Relationships>"#;
    let elsewhere = format!(
        "<w:document {W}><w:body>{}</w:body></w:document>",
        para("在别处")
    );
    let raw = package(&[
        ("_rels/.rels", relations.into()),
        ("word/document2.xml", elsewhere),
    ]);
    assert_eq!(text(&raw, "docx"), "在别处");

    let empty = read(&word("<w:p/>"), "docx", 1000);
    assert_eq!(empty["detail"], "里面没有文字（可能只有图片）");
    let long = read(&word(&para("字").repeat(3000)), "docx", 1000);
    assert_eq!(long["detail"], "只读了前 999 字（全文约 5999 字）");
    assert_eq!(long["truncated"], true);
}

const SHEET: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

/// 一张表的 Excel 文件。
fn sheet(rows: &str, more: &[(&str, String)]) -> Vec<u8> {
    let relation = |target: &str| {
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="x" Target="{target}"/></Relationships>"#
        )
    };
    let mut files = vec![
        (
            "xl/workbook.xml",
            format!(
                r#"<workbook xmlns="{SHEET}" xmlns:r="{}"><sheets><sheet name="表" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
                super::RELATIONS
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            relation("worksheets/sheet1.xml"),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!(r#"<worksheet xmlns="{SHEET}"><sheetData>{rows}</sheetData></worksheet>"#),
        ),
    ];
    files.extend_from_slice(more);
    package(&files)
}
fn cell(place: &str, text: &str) -> String {
    format!(r#"<c r="{place}" t="inlineStr"><is><t>{text}</t></is></c>"#)
}

#[test]
fn excel_numbers_dates_and_shared_text() {
    let styles = format!(
        r#"<styleSheet xmlns="{SHEET}"><numFmts><numFmt numFmtId="170" formatCode="yyyy&quot;年&quot;m&quot;月&quot;"/><numFmt numFmtId="171" formatCode="&quot;Day &quot;0"/></numFmts><cellXfs><xf numFmtId="0"/><xf numFmtId="9"/><xf numFmtId="14"/><xf numFmtId="170"/><xf numFmtId="171"/></cellXfs></styleSheet>"#
    );
    let shared = format!(
        r#"<sst xmlns="{SHEET}"><si><t>第一条</t></si><si><r><t>分成 </t></r><r><t xml:space="preserve">两段</t></r><rPh sb="0" eb="1"><t>注音</t></rPh></si></sst>"#
    );
    let more = [("xl/styles.xml", styles), ("xl/sharedStrings.xml", shared)];
    let value =
        |place: &str, extra: &str, v: &str| format!(r#"<c r="{place}" {extra}><v>{v}</v></c>"#);
    for (cells, want) in [
        (
            [
                ("A1", "", "inf"),
                ("B1", "", "NaN"),
                ("C1", "", "1e400"),
                ("D1", r#"s="1""#, "0.256"),
                ("E1", r#"s="2""#, "nan"),
                ("F1", r#"s="2""#, "46000"),
            ]
            .as_slice(),
            "inf | nan | inf | 25.6% | nan | 2025-12-09",
        ),
        (
            &[
                ("A1", "", "3"),
                ("B1", "", "-0.0"),
                ("C1", "", "0.1"),
                ("D1", "", "123456789012"),
                ("E1", "", "1.5e20"),
                ("F1", "", "0.00001234"),
                ("G1", "", "3.14159265358979"),
            ],
            "3 | 0 | 0.1 | 123456789012 | 1.5e+20 | 1.234e-05 | 3.141592654",
        ),
        // 只有时间的、带时间的，不到一秒的误差要抹平
        (
            &[
                ("A1", r#"s="2""#, "0.39583333333"),
                ("B1", r#"s="3""#, "46000.8125"),
                ("C1", r#"s="4""#, "5"),
                ("D1", r#"s="2""#, "99999999"),
            ],
            "09:30 | 2025-12-09 19:30 | 5 | 99999999",
        ),
        (
            &[
                ("A1", r#"t="s""#, "0"),
                ("B1", r#"t="s""#, "1"),
                ("C1", r#"t="s""#, "9"),
                ("D1", r#"t="b""#, "0"),
                ("E1", r#"t="str""#, "a &amp; b"),
                ("F1", r#"t="e""#, "#N/A"),
            ],
            "第一条 | 分成 两段 |  | FALSE | a & b | #N/A",
        ),
    ] {
        let cells: String = cells
            .iter()
            .map(|(p, extra, v)| value(p, extra, v))
            .collect();
        let raw = sheet(&format!(r#"<row r="1">{cells}</row>"#), &more);
        assert_eq!(text(&raw, "xlsx"), format!("[工作表：表]\n{want}"));
    }
}

#[test]
fn excel_places_and_sparse_rows() {
    // 没写位置的接着往后数，只有格式的空格子也占一格
    let rows = format!(
        r#"<row><c t="str"><v>甲</v></c><c s="1"/><c t="str"><v>丙</v></c></row><row/><row r="9">{}{}<c r="AZ9" s="1"/></row><row r="10">{}</row>"#,
        cell("B9", "一\n二"),
        cell("AB9", "远处"),
        cell("AZ10", "太靠右的不要"),
    );
    assert_eq!(
        text(&sheet(&rows, &[]), "xlsx"),
        "[工作表：表]\n甲 |  | 丙\nB9=一 二; AB9=远处"
    );
    let empty = read(
        &sheet(r#"<row r="1"><c r="A1" s="1"/></row>"#, &[]),
        "xlsx",
        1000,
    );
    assert_eq!(empty["detail"], "共 1 个工作表，都是空的");
}

#[test]
fn huge_sheets_are_read_only_as_far_as_needed() {
    let rows: String = (1..=200_000)
        .map(|i| {
            format!(
                r#"<row r="{i}">{}</row>"#,
                cell(&format!("A{i}"), &format!("第{i}行的数据，有点长"))
            )
        })
        .collect();
    let got = read(&sheet(&rows, &[]), "xlsx", 2000);
    let body = got["text"].as_str().unwrap();
    assert!(body.starts_with("[工作表：表]\n第1行的数据") && body.chars().count() <= 2000);
    assert_eq!(got["detail"], "共 1 个工作表，太长了，只读了前面一部分");
    assert_eq!(got["truncated"], true);

    // 第一行就超长：截断，总比说“表是空的”强
    let row = format!(r#"<row r="1">{}</row>"#, cell("A1", &"长".repeat(2800)));
    let got = read(&sheet(&row, &[]), "xlsx", 2000);
    let body = got["text"].as_str().unwrap();
    assert!(body.starts_with("[工作表：表]\n长长长") && body.chars().count() == 2000);
    assert_eq!(got["truncated"], true);
}

#[test]
fn slides_follow_the_show_order_and_say_where_they_were_cut() {
    let slide = |text: &str| {
        format!(
            r#"<p:sld xmlns:p="p" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:p><a:r><a:t>{text}</a:t></a:r></a:p><a:p/></p:sld>"#
        )
    };
    let relation = |i: usize, to: usize| {
        format!(r#"<Relationship Id="rId{i}" Type="x" Target="slides/slide{to}.xml"/>"#)
    };
    let mut files = vec![
        (
            "ppt/presentation.xml",
            format!(
                r#"<p:presentation xmlns:p="p" xmlns:r="{}"><p:sldId r:id="rId2"/><p:sldId r:id="rId1"/><p:sldId r:id="rId3"/></p:presentation>"#,
                super::RELATIONS
            ),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{}{}{}</Relationships>"#,
                relation(1, 1),
                relation(2, 2),
                relation(3, 10)
            ),
        ),
        ("ppt/slides/slide10.xml", slide("最后")),
        ("ppt/slides/slide1.xml", slide("第一张")),
        ("ppt/slides/slide2.xml", slide(&"字".repeat(50))),
    ];
    let raw = package(&files);
    let long = "字".repeat(50);
    assert_eq!(
        text(&raw, "pptx"),
        format!("[第 1 页]\n{long}\n\n[第 2 页]\n第一张\n\n[第 3 页]\n最后")
    );
    let got = read(&raw, "pptx", 40);
    assert_eq!(got["detail"], "共 3 页，只读到第 1 页");
    assert_eq!(got["truncated"], true);
    let got = read(&raw, "pptx", 71);
    assert_eq!(got["detail"], "共 3 页，只读到第 2 页");
    // 顺序表坏了：照文件名里的编号排，10 在 2 后面
    files[0].1 = "<broken".into();
    assert_eq!(
        text(&package(&files), "pptx"),
        format!("[第 1 页]\n第一张\n\n[第 2 页]\n{long}\n\n[第 3 页]\n最后")
    );
}
