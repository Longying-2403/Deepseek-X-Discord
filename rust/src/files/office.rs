//! Word、Excel、PowerPoint 里的文字。这些文件都是 zip，里面装着 XML。只在子进程里运行。
mod excel;
mod slides;
#[cfg(test)]
mod tests;
mod word;

use super::text::{cut, last_page, tidy};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Cursor, Read},
};
use zip::{ZipArchive, result::ZipError};

/// Word、PPT 里单个 XML 解压后的上限，防 zip 炸弹。
const MAX_XML: u64 = 25 * 1024 * 1024;
/// 设了密码的 Office 文件，和老格式的 .doc、.xls、.ppt，开头都是这个。
const OLE: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const RELATIONS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// 读不了的原因。
enum Broken {
    TooLarge,
    /// 解压出错。
    Damaged,
    /// 解压出来的不对：XML 写坏了，或者缺了该有的部分。
    Invalid,
}
type Result<T> = std::result::Result<T, Broken>;

pub(super) fn read(raw: &[u8], kind: &str, max_chars: usize) -> Value {
    if raw.starts_with(OLE) {
        return json!({"error":"这个 Office 文件设了密码（或者其实是老格式），读不了"});
    }
    let result = Package::open(raw).and_then(|mut package| match kind {
        "docx" => word::read(&mut package, max_chars),
        "xlsx" => excel::read(&mut package, max_chars),
        _ => slides::read(&mut package, max_chars),
    });
    result.unwrap_or_else(|broken| {
        json!({"error": match broken {
            Broken::TooLarge => "文件里的内容太大了，读不了",
            Broken::Damaged => "文件损坏了，打不开",
            Broken::Invalid => "文件损坏了或者格式不对，打不开",
        }})
    })
}

struct Package<'a>(ZipArchive<Cursor<&'a [u8]>>);

impl<'a> Package<'a> {
    fn open(raw: &'a [u8]) -> Result<Self> {
        let archive = ZipArchive::new(Cursor::new(raw));
        archive.map(Self).map_err(|_| Broken::Damaged)
    }

    /// 打开里面的一个文件，边读边解压。没有这个文件时返回 None。
    fn stream(&mut self, name: &str, limit: u64) -> Result<Option<impl Read>> {
        match self.0.by_name(name) {
            Ok(file) if file.size() > limit => Err(Broken::TooLarge),
            // 写的大小可能是假的，读的时候也不能超过
            Ok(file) => Ok(Some(file.take(limit))),
            Err(ZipError::FileNotFound) => Ok(None),
            Err(_) => Err(Broken::Damaged),
        }
    }

    fn text(&mut self, name: &str) -> Result<Option<String>> {
        let Some(mut file) = self.stream(name, MAX_XML)? else {
            return Ok(None);
        };
        let mut raw = Vec::new();
        file.read_to_end(&mut raw).map_err(|_| Broken::Damaged)?;
        // 一般是 UTF-8，也允许开头带标记的 UTF-16
        Ok(Some(encoding_rs::UTF_8.decode(&raw).0.into_owned()))
    }

    /// 这个文件引用了哪些别的文件：编号 → 路径。
    fn relations(&mut self, path: &str) -> Result<HashMap<String, String>> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let list = join(folder, &format!("_rels/{name}.rels"));
        let Some(text) = self.text(&list)? else {
            return Ok(HashMap::new());
        };
        let links = parse(&text)?;
        let links = links
            .descendants()
            .filter(|n| n.tag_name().name() == "Relationship");
        Ok(links
            .filter(|n| n.attribute("TargetMode") != Some("External"))
            .filter_map(|n| Some((n.attribute("Id")?, n.attribute("Target")?)))
            .filter(|(_, target)| !target.is_empty())
            .map(|(id, target)| (id.to_owned(), join(folder, target)))
            .collect())
    }

    /// 文档主体一般在固定的位置，个别软件会放在别处（比如 word/document2.xml），以 _rels/.rels 为准。
    fn main_part(&mut self, usual: &str) -> String {
        self.listed_main().unwrap_or_else(|| usual.to_owned())
    }

    fn listed_main(&mut self) -> Option<String> {
        let text = self.text("_rels/.rels").ok()??;
        let links = parse(&text).ok()?;
        let main = links.descendants().find(|n| {
            let kind = n.attribute("Type").unwrap_or_default();
            kind.ends_with("/officeDocument") && n.attribute("Target").is_some()
        })?;
        Some(join("", main.attribute("Target")?))
    }
}

fn parse(text: &str) -> Result<roxmltree::Document<'_>> {
    roxmltree::Document::parse(text).map_err(|_| Broken::Invalid)
}

/// 相对路径换成 zip 里的路径。以 / 开头的从最外层算起。
fn join(folder: &str, target: &str) -> String {
    let mut parts: Vec<&str> = match target.strip_prefix('/') {
        Some(_) => Vec::new(),
        None => folder.split('/').collect(),
    };
    for part in target.split('/') {
        match part {
            ".." => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    parts.retain(|part| !part.is_empty() && *part != ".");
    parts.join("/")
}
