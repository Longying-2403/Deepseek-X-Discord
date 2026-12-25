//! 跨频道引用跟随目标记录。只记源消息和生成片段的指纹，撤回时不需要再读取原频道。
use super::Store;
use crate::actions::{Action, dump_actions, parse_actions};
use ring::digest::{Context, SHA256};
use rusqlite::{Result, params};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(crate) type Message = (u64, u64);
type Fingerprint = [u8; 32];

fn fingerprint(text: &str, line: Option<usize>) -> Fingerprint {
    let mut digest = Context::new(&SHA256);
    if let Some(n) = line {
        digest.update(&(n as u64).to_le_bytes());
    }
    digest.update(text.as_bytes());
    digest.finish().as_ref().try_into().unwrap()
}

#[derive(Default)]
pub(crate) struct Fragments(HashMap<Fingerprint, Vec<Message>>);

impl Fragments {
    pub fn add(&mut self, text: &str, source: Message) {
        let sources = self.0.entry(fingerprint(text, None)).or_default();
        if !sources.contains(&source) {
            sources.push(source);
        }
    }

    pub fn sources(&self, text: &str, line: Option<usize>) -> &[Message] {
        self.0
            .get(&fingerprint(text, line))
            .map_or(&[], Vec::as_slice)
    }

    // 输入按生成行的位置和内容共同定位。回复可能因未发出而少一段，独立按内容定位。
    pub fn locate<'a>(&mut self, start: usize, lines: impl Iterator<Item = &'a str>) {
        let detached = std::mem::take(&mut self.0);
        for (offset, text) in lines.enumerate() {
            if let Some(sources) = detached.get(&fingerprint(text, None)) {
                self.0
                    .insert(fingerprint(text, Some(start + offset)), sources.clone());
            }
        }
    }

    pub fn save(&self, store: &Store, turn: i64) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut stmt = store.connection().prepare_cached(
            "INSERT INTO turn_sources(turn_id,fragment,source_channel,source_message) VALUES (?,?,?,?)",
        )?;
        for (hash, sources) in &self.0 {
            for &(channel, mid) in sources {
                stmt.execute(params![turn, hash, channel, mid])?;
            }
        }
        Ok(())
    }
}

// 只核对生成时登记的整行。附件的地址、其他字段、用户原话不做子串替换。
pub(crate) fn text_lines(content: &Value) -> impl Iterator<Item = &str> {
    content
        .as_str()
        .into_iter()
        .chain(
            content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("text")?.as_str()),
        )
        .flat_map(|s| s.split('\n'))
}

/// 只抹掉内容，保留这一行在整段里的样子。整理记忆和压缩时靠缩进、开头和结尾认出别的频道带来的整段。
fn blank(line: &str) -> String {
    if line.starts_with("（你翻了") {
        // 标题里只有要找的那个词是撤回的内容。
        let head = line.split("，找的是「").next().unwrap_or(line);
        return format!("{}：）", head.trim_end_matches("：）"));
    }
    let indent = &line[..line.len() - line.trim_start_matches(' ').len()];
    let end = if line.ends_with('）') { "）" } else { "" };
    format!("{indent}〔这条记录已撤回〕{end}")
}

fn redact(content: &mut Value, assistant: bool, removed: &HashSet<Fingerprint>) {
    let gone = |s: &str| removed.contains(&fingerprint(s, None));
    if assistant {
        if let Value::String(raw) = content {
            let (mut actions, _) = parse_actions(raw);
            actions.retain_mut(|a| match a {
                Action::Reply { messages, .. } => {
                    messages.retain(|m| !gone(m));
                    !messages.is_empty()
                }
                Action::Recall { about, .. } => {
                    if about.as_deref().is_some_and(gone) {
                        *about = None;
                    }
                    true
                }
                _ => true,
            });
            *raw = dump_actions(&actions);
        }
        return;
    }
    let lines = text_lines(content).map(str::to_owned).collect::<Vec<_>>();
    let exact = (lines.iter().enumerate())
        .filter(|&(n, line)| removed.contains(&fingerprint(line, Some(n))))
        .map(|(n, _)| n)
        .collect::<HashSet<_>>();
    // 前面的行可能被别处删过几行，比如换回 Python 版期间。位置对不上时按挪动过的位置再找。
    let moved = if exact.len() < removed.len() {
        let spare = lines.len() + 200;
        (lines.iter().enumerate())
            .filter(|&(n, line)| {
                !exact.contains(&n)
                    && (n + 1..spare).any(|at| removed.contains(&fingerprint(line, Some(at))))
            })
            .map(|(n, _)| n)
            .collect()
    } else {
        HashSet::new()
    };
    let mut number = 0;
    let mut replace = |text: &mut String| {
        *text = text
            .split('\n')
            .map(|line| {
                let n = number;
                number += 1;
                if exact.contains(&n) || moved.contains(&n) {
                    blank(line)
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    };
    match content {
        Value::String(s) => replace(s),
        Value::Array(parts) => {
            for part in parts {
                if let Some(Value::String(s)) = part.get_mut("text") {
                    replace(s);
                }
            }
        }
        _ => {}
    }
}

impl Store {
    /// 同步读取附件与翻记录时，工具输出先放文档，后放引用。
    /// 去掉文档会改变后面各行的位置，按未变的尾部同步移动对应指纹。
    pub(super) fn relocate_recall(&self, turn: i64, before: &Value, after: &Value) -> Result<()> {
        let hashes = self
            .db
            .prepare_cached("SELECT fragment FROM turn_sources WHERE turn_id=?")?
            .query_map([turn], |r| r.get::<_, Fingerprint>(0))?
            .collect::<Result<HashSet<_>>>()?;
        if hashes.is_empty() {
            return Ok(());
        }
        let old = text_lines(before).collect::<Vec<_>>();
        let new = text_lines(after).collect::<Vec<_>>();
        if old.len() <= new.len() {
            return Ok(());
        }
        let removed = old.len() - new.len();
        let tail = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        for (n, line) in new.iter().enumerate().skip(new.len() - tail) {
            let previous = fingerprint(line, Some(n + removed));
            if hashes.contains(&previous) {
                self.db.execute(
                    "UPDATE turn_sources SET fragment=? WHERE turn_id=? AND fragment=?",
                    params![fingerprint(line, Some(n)), turn, previous],
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn turn_sources(&self, key: i64) -> Result<HashMap<i64, Fragments>> {
        let mut result = HashMap::<i64, Fragments>::new();
        let mut stmt = self.db.prepare_cached(
            "SELECT s.turn_id,s.fragment,s.source_channel,s.source_message
             FROM turns t JOIN turn_sources s ON s.turn_id=t.id WHERE t.channel_id=?",
        )?;
        let mut rows = stmt.query([key])?;
        while let Some(row) = rows.next()? {
            result
                .entry(row.get(0)?)
                .or_default()
                .0
                .entry(row.get(1)?)
                .or_default()
                .push((row.get(2)?, row.get(3)?));
        }
        Ok(result)
    }

    /// 与原消息的删除同一事务。批量撤回时每个目标轮次只解码和重写一次。
    pub(crate) fn withdraw_sources(&self, channel: i64, ids: &[i64]) -> Result<()> {
        let mut affected = HashMap::<i64, (bool, HashSet<Fingerprint>)>::new();
        let mut stmt = self.db.prepare_cached(
            "SELECT s.turn_id,t.role='assistant',s.fragment FROM turn_sources s
             JOIN turns t ON t.id=s.turn_id WHERE s.source_channel=? AND s.source_message=?",
        )?;
        for &mid in ids {
            let mut rows = stmt.query([channel, mid])?;
            while let Some(row) = rows.next()? {
                let assistant = row.get(1)?;
                affected
                    .entry(row.get(0)?)
                    .or_insert_with(|| (assistant, HashSet::new()))
                    .1
                    .insert(row.get(2)?);
            }
        }
        for (id, (assistant, removed)) in affected {
            if let Some(mut content) = self.turn_content(id)? {
                redact(&mut content, assistant, &removed);
                self.update_turn(id, &content)?;
            }
            for hash in removed {
                self.db.execute(
                    "DELETE FROM turn_sources WHERE turn_id=? AND fragment=?",
                    params![id, hash],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "（大厅 最近：";
    const SAID: &str = "  甲：今晚聚餐";
    const REST: &str = "  乙：带上伞）";

    fn marks(line: &str, at: usize) -> HashSet<Fingerprint> {
        [fingerprint(line, Some(at))].into()
    }

    /// 整理记忆时靠缩进和括号认出别的频道带来的整段，抹掉一句不能让后面的变成这里的人说的。
    #[test]
    fn a_withdrawn_line_keeps_the_shape_of_its_block() {
        for (line, at, expected) in [
            (SAID, 1, format!("{HEAD}\n  〔这条记录已撤回〕\n{REST}")),
            (REST, 2, format!("{HEAD}\n{SAID}\n  〔这条记录已撤回〕）")),
        ] {
            let mut content = Value::from(format!("{HEAD}\n{SAID}\n{REST}"));
            redact(&mut content, false, &marks(line, at));
            assert_eq!(content, Value::from(expected));
        }
        let mut head = Value::from("（你翻了 #记录，找的是「紫荆花园」：）");
        let line = head.as_str().unwrap().to_owned();
        redact(&mut head, false, &marks(&line, 0));
        assert_eq!(head, Value::from("（你翻了 #记录：）"));
    }

    /// 前面的行被别处删过几行，位置对不上了，也要找得到。分不清是哪一句时都抹掉。
    #[test]
    fn a_withdrawn_line_is_found_after_lines_above_it_were_dropped() {
        let mut content = Value::from(format!("{SAID}\n{HEAD}\n{SAID}\n{REST}"));
        redact(&mut content, false, &marks(SAID, 9));
        let left = content.as_str().unwrap().matches("今晚聚餐").count();
        assert_eq!(left, 0);
        let mut content = Value::from(format!("{SAID}\n{HEAD}\n{SAID}\n{REST}"));
        redact(&mut content, false, &marks(SAID, 2));
        assert_eq!(
            content,
            Value::from(format!("{SAID}\n{HEAD}\n  〔这条记录已撤回〕\n{REST}"))
        );
    }
}
