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
    let mut number = 0;
    let mut replace = |text: &mut String| {
        *text = text
            .split('\n')
            .map(|line| {
                let key = fingerprint(line, Some(number));
                number += 1;
                if removed.contains(&key) {
                    "（这条记录已撤回）"
                } else {
                    line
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
