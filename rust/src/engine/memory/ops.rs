//! 聊天和整理共用的写入规则。敏感性按整批操作开始之前的内容判断。
use crate::{
    config::EngineConfig,
    memory::MemoryOp,
    store::{
        MemoryStore,
        memories::{DmMemory, clean_memory},
    },
    textutil::is_space,
};
use caseless::Caseless;
use rusqlite::Result;
use std::collections::{BTreeMap, HashSet};

fn squash(text: &str) -> String {
    text.chars()
        .filter(|&c| !is_space(c))
        .default_case_fold()
        .collect()
}

fn pairs(text: &str) -> HashSet<(char, char)> {
    text.chars().zip(text.chars().skip(1)).collect()
}

fn similar(needed: &HashSet<(char, char)>, actual: &HashSet<(char, char)>) -> bool {
    needed.len() >= 3 && needed.intersection(actual).count() * 5 >= needed.len() * 3
}

/// 一次准备一段回复，再逐条核对来源。短消息也认整句，长消息可能只摘了其中一小段。
/// 只有当前频道确实出现过的原文才豁免，不能因为问句与答案相似就放过答案。
pub(in crate::engine) fn quotes_message(text: &str, asked: &str) -> impl Fn(&str) -> bool + use<> {
    let text = squash(text);
    let asked = squash(asked);
    let grams = pairs(&text);
    let local = pairs(&asked);
    let mut fragments: HashSet<[char; 4]> = text
        .chars()
        .collect::<Vec<_>>()
        .array_windows::<4>()
        .copied()
        .collect();
    // 只复述提问中的词语（如“嘉宾签到暗号”）并不等于说出了答案。
    for phrase in asked.chars().collect::<Vec<_>>().array_windows::<4>() {
        fragments.remove(phrase);
    }
    move |original| {
        let original = squash(original);
        if original.is_empty() || asked.contains(&original) {
            return false;
        }
        if text.contains(&original)
            || original
                .chars()
                .collect::<Vec<_>>()
                .array_windows::<4>()
                .any(|w| fragments.contains(w))
        {
            return true;
        }
        let needed = pairs(&original);
        similar(&needed, &grams)
            && needed
                .intersection(&grams)
                .any(|pair| !local.contains(pair))
    }
}

/// 一段话，用来逐条核对它涉及了哪些内容。原本就公开的 already 不算。
pub struct Speech {
    text: (String, HashSet<(char, char)>),
    already: (String, HashSet<(char, char)>),
}

impl Speech {
    pub fn new(text: &str, already: &str) -> Self {
        let split = |s: &str| {
            let s = squash(s);
            let grams = pairs(&s);
            (s, grams)
        };
        Self {
            text: split(text),
            already: split(already),
        }
    }

    /// 四字以上的原话或六成相邻字对相符时视为涉及同一件事。
    pub fn mentions(&self, secret: &str) -> bool {
        let secret = squash(secret);
        if secret.chars().count() < 4 {
            return false;
        }
        let needed = pairs(&secret);
        let overlaps =
            |(s, grams): &(String, HashSet<_>)| s.contains(&secret) || similar(&needed, grams);
        overlaps(&self.text) && !overlaps(&self.already)
    }
}

pub fn reveals(text: &str, secrets: &[String], already: &str) -> bool {
    if secrets.is_empty() || text.is_empty() {
        return false;
    }
    let speech = Speech::new(text, already);
    secrets.iter().any(|secret| speech.mentions(secret))
}

pub fn memory_op(
    memory: &MemoryStore,
    cfg: &EngineConfig,
    scope: i64,
    op: &MemoryOp,
    via: &str,
    now: f64,
    origin: Option<i64>,
) -> Result<bool> {
    let text = match op {
        MemoryOp::Add { text, .. }
        | MemoryOp::Edit {
            text: Some(text), ..
        } => clean_memory(text),
        MemoryOp::Edit { text: None, .. } => return Ok(false),
        MemoryOp::Delete(no) => return memory.delete(scope, i64::from(*no)),
    };
    if text.is_empty() || text.chars().count() > cfg.memory_entry_chars {
        return Ok(false);
    }
    if let MemoryOp::Edit { no, .. } = op {
        let no = i64::from(*no);
        if !memory.get(scope, no)?.is_some_and(|m| m.text != text) {
            return Ok(false);
        }
        return memory.edit(scope, no, &text, via, now);
    }
    let entries = memory.entries(scope)?;
    if entries.len() >= cfg.memory_max_entries || entries.iter().any(|e| e.text == text) {
        return Ok(false);
    }
    memory.add(scope, &text, via, now, origin)?;
    Ok(true)
}

/// 本批只改为敏感、没有写正文的条目也要保护。不能在同一回答里又把它存为公开内容。
pub(in crate::engine) fn batch_secrets<'a>(
    entries: &[DmMemory],
    ops: impl IntoIterator<Item = &'a MemoryOp>,
) -> Vec<String> {
    let mut secrets: Vec<_> = entries
        .iter()
        .filter(|e| e.sensitive)
        .map(|e| e.text.clone())
        .collect();
    for op in ops {
        match op {
            MemoryOp::Add { text, sensitive } if *sensitive != Some(false) => {
                secrets.push(clean_memory(text))
            }
            MemoryOp::Edit {
                no,
                text,
                sensitive,
            } => {
                let old = entries.iter().find(|e| e.no == i64::from(*no));
                if *sensitive == Some(true)
                    && let Some(e) = old.filter(|e| !e.sensitive)
                {
                    secrets.push(e.text.clone());
                }
                if let Some(text) = text
                    && (*sensitive != Some(false) || old.is_some_and(|e| e.sensitive))
                {
                    secrets.push(clean_memory(text));
                }
            }
            _ => {}
        }
    }
    secrets
}

#[derive(Default)]
pub struct DmResult {
    pub done: Vec<bool>,
    pub secret: bool,
    pub withdraw: bool,
}

pub fn apply_dm_ops(
    memory: &MemoryStore,
    cfg: &EngineConfig,
    user: i64,
    ops: &[MemoryOp],
    via: &str,
    now: f64,
    may_lower: bool,
) -> Result<DmResult> {
    if ops.is_empty() {
        return Ok(DmResult::default());
    }
    let tx = memory.connection().unchecked_transaction()?;
    let entries = memory.dm_entries(user)?;
    let secrets = batch_secrets(&entries, ops);
    let mut current = entries
        .into_iter()
        .map(|e| (e.no, e))
        .collect::<BTreeMap<_, _>>();
    let mut result = DmResult::default();
    let mut removed = false;
    let valid = |s: &str| !s.is_empty() && s.chars().count() <= cfg.dm_memory_entry_chars;
    for op in ops {
        let changed = match op {
            MemoryOp::Add { text, sensitive } => {
                let text = clean_memory(text);
                if !valid(&text)
                    || current.len() >= cfg.dm_memory_max_entries
                    || current.values().any(|e| e.text == text)
                {
                    false
                } else {
                    let flag = *sensitive != Some(false) || reveals(&text, &secrets, "");
                    let id = memory.insert_dm(user, &text, flag, via, now)?;
                    current.insert(
                        id,
                        memory
                            .dm_get(user, id)?
                            .ok_or(rusqlite::Error::QueryReturnedNoRows)?,
                    );
                    result.secret |= flag;
                    true
                }
            }
            MemoryOp::Edit {
                no,
                text,
                sensitive,
            } => {
                let no = i64::from(*no);
                let revised = text.as_deref().map(clean_memory);
                if let Some(old) = current.get_mut(&no)
                    && revised.as_deref().is_none_or(valid)
                    && (revised.is_some() || sensitive.is_some())
                {
                    let flag = match revised.as_deref() {
                        Some(text) => {
                            *sensitive != Some(false)
                                || old.sensitive
                                || reveals(text, &secrets, "")
                        }
                        None => {
                            *sensitive == Some(true)
                                || (old.sensitive && (!may_lower || via != "chat"))
                        }
                    };
                    let ok = memory.dm_edit(user, no, revised.as_deref(), Some(flag), via, now)?;
                    if ok {
                        let raised = flag && !old.sensitive;
                        result.secret |= raised;
                        result.withdraw |= raised;
                        if let Some(text) = revised {
                            removed |= !old.sensitive && old.text != text;
                            old.text = text;
                        }
                        old.sensitive = flag;
                    }
                    ok
                } else {
                    false
                }
            }
            MemoryOp::Delete(no) => {
                let no = i64::from(*no);
                let ok = memory.dm_delete(user, no)?;
                if ok {
                    removed |= current.remove(&no).is_some_and(|e| !e.sensitive);
                }
                ok
            }
        };
        result.done.push(changed);
    }
    result.withdraw |= removed && (via == "chat" || result.secret);
    tx.commit()?;
    Ok(result)
}
