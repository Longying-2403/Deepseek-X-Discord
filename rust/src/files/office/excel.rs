//! Excel 表格：一张表一段，一行一行读。大表边解压边读，读够了就停。
use super::{Broken, Package, RELATIONS, Result, parse, tidy};
use chrono::{Datelike, NaiveDate, TimeDelta};
use quick_xml::{
    Reader, XmlVersion,
    escape::resolve_predefined_entity,
    events::{BytesStart, Event},
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufReader, Read},
    sync::LazyLock,
};

/// 工作表解压后的上限。边读边停，所以比别的 XML 大得多。
const MAX_SHEET: u64 = 400 * 1024 * 1024;
const MAX_SHARED: usize = 300_000;
const MAX_SHEETS: usize = 10;
const MAX_COLUMNS: usize = 50;

pub(super) fn read(package: &mut Package, max_chars: usize) -> Result<Value> {
    let main = package.main_part("xl/workbook.xml");
    let Some(text) = package.text(&main)? else {
        return Ok(json!({"error":"不是有效的 Excel 文件"}));
    };
    let files = package.relations(&main)?;
    let book = parse(&text)?;
    let since_1904 = book.descendants().any(|n| {
        let flag = n.attribute("date1904").unwrap_or_default();
        n.tag_name().name() == "workbookPr" && matches!(flag, "1" | "true")
    });
    let sheets = book
        .descendants()
        .filter(|n| n.tag_name().name() == "sheet");
    let sheets: Vec<_> = sheets
        .filter_map(|n| {
            let file = files.get(n.attribute((RELATIONS, "id"))?)?;
            Some((n.attribute("name").unwrap_or("?"), file))
        })
        .collect();
    let table = Table {
        shared: shared_strings(package)?,
        styles: styles(package)?,
        since_1904,
    };

    let (mut parts, mut used, mut truncated) = (Vec::new(), 0, sheets.len() > MAX_SHEETS);
    for (name, file) in sheets.iter().take(MAX_SHEETS) {
        let title = format!("[工作表：{name}]");
        let left = max_chars.saturating_sub(used + title.chars().count() + 1);
        if left < 20 {
            truncated = true;
            break;
        }
        let (rows, cut) = table.rows(package, file, left, parts.is_empty())?;
        if !rows.is_empty() {
            let part = format!("{title}\n{}", rows.join("\n"));
            used += part.chars().count() + 2;
            parts.push(part);
        }
        if cut {
            truncated = true;
            break;
        }
    }
    let mut detail = format!("共 {} 个工作表", sheets.len());
    if parts.is_empty() {
        detail += "，都是空的";
        return Ok(json!({"kind":"Excel 表格","detail":detail}));
    }
    if truncated {
        detail += "，太长了，只读了前面一部分";
    }
    let text = tidy(&parts.join("\n\n"));
    Ok(json!({"kind":"Excel 表格","text":text,"detail":detail,"truncated":truncated}))
}

#[derive(Clone, Copy)]
enum Style {
    Date,
    Percent,
}

struct Table {
    /// 重复的文字只存一份，格子里写的是编号。
    shared: Vec<String>,
    /// 格子的样式编号 → 按日期还是百分比显示。
    styles: HashMap<usize, Style>,
    /// 老的 Mac 版 Excel 从 1904 年算起。
    since_1904: bool,
}

type Xml<R> = Reader<BufReader<R>>;
const XML: XmlVersion = XmlVersion::Implicit1_0;

fn next<'b, R: Read>(xml: &mut Xml<R>, buffer: &'b mut Vec<u8>) -> Result<Event<'b>> {
    buffer.clear();
    xml.read_event_into(buffer).map_err(|e| match e {
        quick_xml::Error::Io(_) => Broken::Damaged,
        _ => Broken::Invalid,
    })
}

fn attribute(tag: &BytesStart, name: &str) -> Option<String> {
    let found = tag.try_get_attribute(name).ok()??;
    Some(found.normalized_value(XML).ok()?.into_owned())
}

/// 把这一段文字接在后面。&amp; 这类写法是单独的一段。
fn append(text: &mut String, part: &Event) -> Result<()> {
    match part {
        Event::Text(part) => text.push_str(&part.xml_content(XML)),
        Event::CData(part) => text.push_str(&part.xml_content(XML)),
        Event::GeneralRef(part) => match part.resolve_char_ref() {
            Ok(Some(c)) => text.push(c),
            _ => text.push_str(resolve_predefined_entity(part).ok_or(Broken::Invalid)?),
        },
        _ => (),
    }
    Ok(())
}

/// 读出一个元素里的文字，直到它结束。文字可能分成几段（r/t），注音（rPh）不要。
fn words<R: Read>(xml: &mut Xml<R>, buffer: &mut Vec<u8>) -> Result<String> {
    let (mut text, mut depth, mut phonetic, mut inside) = (String::new(), 0, 0, false);
    loop {
        match next(xml, buffer)? {
            Event::Start(tag) => {
                depth += 1;
                match tag.local_name().as_ref() {
                    "rPh" => phonetic = depth,
                    "t" => inside = phonetic == 0,
                    _ => (),
                }
            }
            Event::End(_) if depth == 0 => return Ok(text),
            Event::End(_) => {
                if phonetic == depth {
                    phonetic = 0;
                }
                inside = false;
                depth -= 1;
            }
            Event::Eof => return Err(Broken::Invalid),
            part if inside => append(&mut text, &part)?,
            _ => (),
        }
    }
}

/// <v> 里直接写着的值。
fn value<R: Read>(xml: &mut Xml<R>, buffer: &mut Vec<u8>) -> Result<String> {
    let mut text = String::new();
    loop {
        match next(xml, buffer)? {
            Event::End(_) => return Ok(text),
            Event::Eof => return Err(Broken::Invalid),
            part => append(&mut text, &part)?,
        }
    }
}

fn shared_strings(package: &mut Package) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let Some(file) = package.stream("xl/sharedStrings.xml", MAX_SHEET)? else {
        return Ok(found);
    };
    let (mut xml, mut buffer) = (Reader::from_reader(BufReader::new(file)), Vec::new());
    // 前面几行用到的文字都排在前面，读这么多够用了
    while found.len() < MAX_SHARED {
        match next(&mut xml, &mut buffer)? {
            Event::Start(tag) if tag.local_name().as_ref() == "si" => {
                found.push(words(&mut xml, &mut buffer)?);
            }
            Event::Empty(tag) if tag.local_name().as_ref() == "si" => found.push(String::new()),
            Event::Eof => break,
            _ => (),
        }
    }
    Ok(found)
}

fn styles(package: &mut Package) -> Result<HashMap<usize, Style>> {
    let Some(text) = package.text("xl/styles.xml")? else {
        return Ok(HashMap::new());
    };
    let doc = parse(&text)?;
    let number = |n: &roxmltree::Node, name| n.attribute(name)?.parse::<u32>().ok();
    let custom: HashMap<_, _> = (doc.descendants())
        .filter(|n| n.tag_name().name() == "numFmt")
        .filter_map(|n| Some((number(&n, "numFmtId")?, n.attribute("formatCode")?)))
        .collect();
    let formats = doc.descendants().find(|n| n.tag_name().name() == "cellXfs");
    let formats = formats.into_iter().flat_map(|n| n.children());
    Ok(formats
        .filter(|n| n.tag_name().name() == "xf")
        .enumerate()
        .filter_map(|(i, n)| {
            let style = match number(&n, "numFmtId").unwrap_or(0) {
                14..=22 | 27..=36 | 45..=47 | 50..=58 => Style::Date,
                9 | 10 => Style::Percent,
                id => shown_as(custom.get(&id)?)?,
            };
            Some((i, style))
        })
        .collect())
}

/// 自己写的显示格式，比如 yyyy"年"m"月"。
fn shown_as(code: &str) -> Option<Style> {
    static PLAIN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""[^"]*"|\[[^\]]*\]|\\."#).unwrap());
    static DATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[yYdD]|[hH].*[mM]|[mM].*[sS]").unwrap());
    // 引号里的文字、[颜色] 和转义的字不算
    let code = PLAIN.replace_all(code, "");
    if code.contains('%') {
        Some(Style::Percent)
    } else {
        DATE.is_match(&code).then_some(Style::Date)
    }
}

impl Table {
    /// 一张表的内容，最多 left 个字。first：前面的表都没有内容，第一行再长也要给一点。
    fn rows(
        &self,
        package: &mut Package,
        file: &str,
        mut left: usize,
        first: bool,
    ) -> Result<(Vec<String>, bool)> {
        let mut rows = Vec::new();
        let Some(file) = package.stream(file, MAX_SHEET)? else {
            return Ok((rows, false));
        };
        let (mut xml, mut buffer) = (Reader::from_reader(BufReader::new(file)), Vec::new());
        let (mut count, mut number) = (0, String::new());
        // 没写是第几列的格子，接着上一个往后数
        let (mut cells, mut after) = (BTreeMap::<usize, String>::new(), 0);
        let place = |tag: &BytesStart, after: usize| {
            let named = attribute(tag, "r").and_then(|r| column(&r));
            named.unwrap_or(after)
        };
        loop {
            match next(&mut xml, &mut buffer)? {
                Event::Start(tag) if tag.local_name().as_ref() == "row" => {
                    count += 1;
                    number = attribute(&tag, "r").unwrap_or_else(|| count.to_string());
                    cells.clear();
                    after = 0;
                }
                // 只有格式、没有内容的格子
                Event::Empty(tag) if tag.local_name().as_ref() == "c" => {
                    after = place(&tag, after) + 1;
                }
                Event::Start(tag) if tag.local_name().as_ref() == "c" => {
                    let column = place(&tag, after);
                    after = column + 1;
                    let kind = attribute(&tag, "t").unwrap_or_default();
                    let style = attribute(&tag, "s").and_then(|s| s.parse().ok());
                    let value = self.cell(&mut xml, &mut buffer, &kind, style.unwrap_or(0))?;
                    if column < MAX_COLUMNS {
                        cells.insert(column, value);
                    }
                }
                Event::End(tag) if tag.local_name().as_ref() == "row" => {
                    if cells.values().all(String::is_empty) {
                        continue;
                    }
                    let line = line(&cells, &number);
                    let length = line.chars().count() + 1;
                    if length > left {
                        if first && rows.is_empty() {
                            rows.push(line.chars().take(left).collect());
                        }
                        return Ok((rows, true));
                    }
                    left -= length;
                    rows.push(line);
                }
                Event::Eof => return Ok((rows, false)),
                _ => (),
            }
        }
    }

    /// 一个格子，读到它结束。
    fn cell<R: Read>(
        &self,
        xml: &mut Xml<R>,
        buffer: &mut Vec<u8>,
        kind: &str,
        style: usize,
    ) -> Result<String> {
        let mut text = String::new();
        loop {
            match next(xml, buffer)? {
                Event::Start(tag) => match tag.local_name().as_ref() {
                    "is" => text = words(xml, buffer)?,
                    "v" => text = value(xml, buffer)?,
                    _ => {
                        let end = tag.to_end().into_owned();
                        xml.read_to_end_into(end.name(), &mut Vec::new())
                            .map_err(|_| Broken::Invalid)?;
                    }
                },
                Event::End(_) => break,
                Event::Eof => return Err(Broken::Invalid),
                _ => (),
            }
        }
        Ok(match kind {
            "s" => {
                let shared = text
                    .trim()
                    .parse()
                    .ok()
                    .and_then(|i: usize| self.shared.get(i));
                shared.cloned().unwrap_or_default()
            }
            "b" => if text == "1" { "TRUE" } else { "FALSE" }.into(),
            "inlineStr" | "str" | "e" | "d" => text,
            _ => match text.trim().parse::<f64>() {
                Ok(value) => self.number(value, style),
                Err(_) => text,
            },
        })
    }

    fn number(&self, value: f64, style: usize) -> String {
        match self.styles.get(&style).filter(|_| value.is_finite()) {
            Some(Style::Date) => date(value, self.since_1904).unwrap_or_else(|| number(value)),
            Some(Style::Percent) => number(value * 100.) + "%",
            None => number(value),
        }
    }
}

/// 最多 10 位有效数字，不带多余的 0。
fn number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string().to_lowercase();
    }
    if value == value.trunc() && value.abs() < 1e15 {
        return format!("{value:.0}").replace("-0", "0");
    }
    let shown = format!("{value:.9e}");
    let (digits, exponent) = shown.split_once('e').expect("科学记数法");
    let exponent: i32 = exponent.parse().expect("指数");
    let trim = |s: &str| s.trim_end_matches('0').trim_end_matches('.').to_owned();
    if (-4..10).contains(&exponent) {
        trim(&format!("{value:.*}", (9 - exponent) as usize))
    } else {
        format!("{}e{exponent:+03}", trim(digits))
    }
}

/// Excel 里的日期是从某一天算起的天数，小数是几点几分。
fn date(days: f64, since_1904: bool) -> Option<String> {
    let start = if since_1904 {
        NaiveDate::from_ymd_opt(1904, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(1899, 12, 30)
    };
    let seconds = (days * 86400.).round();
    let step = (seconds.abs() < 1e12).then_some(seconds as i64)?;
    let when = start?.and_hms_opt(0, 0, 0)?;
    let when = when.checked_add_signed(TimeDelta::try_seconds(step)?)?;
    if !(1..=9999).contains(&when.year()) {
        return None;
    }
    let shown = if days < 1. {
        when.format("%H:%M")
    } else if days == days.trunc() {
        when.format("%Y-%m-%d")
    } else {
        when.format("%Y-%m-%d %H:%M")
    };
    Some(shown.to_string())
}

/// “AB12” 是第几列，从 0 数起。
fn column(reference: &str) -> Option<usize> {
    let letters = reference.bytes().take_while(u8::is_ascii_alphabetic);
    let index = letters.fold(0_usize, |n, b| {
        n.saturating_mul(26)
            .saturating_add(usize::from(b.to_ascii_uppercase() - b'A') + 1)
    });
    index.checked_sub(1)
}

fn column_name(mut index: usize) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, char::from(b'A' + (index % 26) as u8));
        if index < 26 {
            return name;
        }
        index = index / 26 - 1;
    }
}

/// 一行表格转成文字。空格子太多的行写成“Z6=值”，免得一长串空列。
fn line(cells: &BTreeMap<usize, String>, number: &str) -> String {
    let flat = |text: &str| text.replace('\n', " ");
    let filled: Vec<_> = cells.iter().filter(|(_, text)| !text.is_empty()).collect();
    let width = cells.keys().max().map_or(0, |last| last + 1);
    let empty = width - filled.len();
    if empty > 8 && empty > 2 * filled.len() {
        let named = filled.iter();
        let named = named.map(|(i, text)| format!("{}{number}={}", column_name(**i), flat(text)));
        return named.collect::<Vec<_>>().join("; ");
    }
    let last = filled.last().map_or(0, |(i, _)| **i + 1);
    let texts = (0..last).map(|i| cells.get(&i).map_or_else(String::new, |text| flat(text)));
    texts.collect::<Vec<_>>().join(" | ")
}
