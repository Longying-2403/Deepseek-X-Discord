//! 聊天和整理共用的写入规则。敏感性按整批操作开始之前的内容判断。
use crate::{
    config::EngineConfig,
    memory::MemoryOp,
    store::{
        MemoryStore,
        memories::{DmMemory, clean_memory},
    },
    textutil::{is_space, message_tokens, names_secret, recognizable},
};
use caseless::Caseless;
use rusqlite::Result;
use std::collections::{BTreeMap, HashMap, HashSet};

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

// 整句照搬时，三个有辨识度的字就够。只有一部分相同时要四个，凑巧说到同一个词的不算。
const WHOLE: usize = 6;
const PART: usize = 8;

/// 这段话有没有用到某条消息的内容。汉字逐字、英文逐词比对，看相同的那一串好不好认。
/// “好”“可以”“？”这样的短消息，和“今天晚上”这样谁都会说的话不算。提问里已经说过的也不算。
pub(in crate::engine) fn quotes_message(text: &str, asked: &str) -> impl Fn(&str) -> bool + use<> {
    let text = message_tokens(text);
    let asked = message_tokens(asked);
    let grams = text
        .windows(2)
        .map(<[String]>::to_vec)
        .collect::<HashSet<_>>();
    let local = asked
        .windows(2)
        .map(<[String]>::to_vec)
        .collect::<HashSet<_>>();
    // 每个词是不是提问里那串话的一部分。编号单独出现也算说过。
    let given = (0..text.len())
        .map(|i| {
            let pair = |i: usize| text.get(i..i + 2).is_some_and(|p| local.contains(p));
            let telling = text[i].contains(|c: char| c.is_ascii_digit())
                || recognizable([&text[i]], false) >= WHOLE;
            pair(i) || i > 0 && pair(i - 1) || telling && asked.contains(&text[i])
        })
        .collect::<Vec<_>>();
    let mut places = HashMap::<_, Vec<_>>::new();
    for (i, word) in text.iter().enumerate() {
        places.entry(word.clone()).or_default().push(i);
    }
    move |original| {
        let words = message_tokens(original);
        if words.is_empty() || asked.windows(words.len()).any(|s| s == words) {
            return false;
        }
        let secret = names_secret(&words);
        if recognizable(&words, secret) >= WHOLE && text.windows(words.len()).any(|s| s == words) {
            return true;
        }
        for (j, word) in words.iter().enumerate() {
            for &i in places.get(word).into_iter().flatten() {
                // 从每一串相同内容的开头往后数。
                if i > 0 && j > 0 && text[i - 1] == words[j - 1] {
                    continue;
                }
                let same = std::iter::zip(&text[i..], &words[j..])
                    .take_while(|(a, b)| a == b)
                    .count();
                let fresh = (i..i + same).filter(|&k| !given[k]).map(|k| &text[k]);
                if recognizable(fresh, secret) >= PART {
                    return true;
                }
            }
        }
        // 改了几个字的转述。相同的那些字合起来也要够好认，“看电影”“打游戏”这样的话题不算。
        let needed = words
            .windows(2)
            .filter(|p| recognizable(*p, secret) > 2)
            .collect::<HashSet<_>>();
        let same = (needed.iter().copied())
            .filter(|&p| grams.contains(p))
            .collect::<Vec<_>>();
        needed.len() >= 3
            && same.len() * 5 >= needed.len() * 3
            && recognizable(same.iter().copied().flatten(), secret) >= PART
            && same.iter().any(|&p| !local.contains(p))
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

#[cfg(test)]
mod tests {
    use super::quotes_message;

    #[test]
    fn a_quote_shares_something_recognizable() {
        for (original, asked, text) in [
            ("我家在南京路八号", "", "他家好像在南京路八号"),
            ("要提前到场，签到暗号是紫荆花园", "暗号是啥", "紫荆花园"),
            ("我的手机号是 13800001111", "", "打 13800001111"),
            ("房间号 7254", "怎么进去", "房间号 7254"),
            ("王小明跟李静分手了", "", "听说王小明和李静分手了"),
            ("我們週六去淡水看夕陽", "", "他們週六去淡水看夕陽"),
            ("簽到暗號是紫荊花園", "", "签到暗号是紫荆花园"),
            ("家里 wifi 密码 k7Qm2xPz9", "", "WiFi 密码是 k7Qm2xPz9"),
            ("k7Qm2xPz9", "", "就是 k7Qm2xPz9"),
            ("门禁密码 2580", "怎么进去", "密码是 2580"),
            ("The PIN is 4071", "", "try 4071"),
            ("待撤回", "", "小明说待撤回"),
            ("Lavender", "What color?", "It was LAVENDER."),
            // 提问里只说了前半句，答案不是他给的。
            ("嘉宾签到暗号是紫荆花园", "嘉宾签到暗号是什么", "是紫荆花园"),
        ] {
            assert!(quotes_message(text, asked)(original), "{original} / {text}");
        }
        for (original, asked, text) in [
            ("好", "", "好，下午见"),
            ("？", "", "要不要试试？"),
            ("不知道", "", "我也不知道"),
            ("今天晚上吃什么好呢", "", "今天晚上吃什么都行"),
            ("哈哈哈哈哈哈哈哈哈哈", "", "哈哈哈哈哈哈哈哈哈哈笑死"),
            ("明年 2026 年再说", "", "2026 年再说"),
            ("a 1000 piece puzzle", "", "about 1000 people"),
            ("看电影吗", "", "那就去看电影吧"),
            ("打游戏吗", "", "去打游戏啊"),
            ("4090 好贵", "", "4090 跑得动 1080p"),
            ("iphone15pro 好贵", "", "iphone15pro 拍照不错"),
            ("4k60fps 才流畅", "", "4k60fps 很吃显卡"),
            ("pin 一下 1080p 那条", "", "1080p 就够了"),
            ("门禁密码 2580", "密码是不是 2580", "对，2580"),
            ("sounds good, see you tomorrow", "", "sounds good to me"),
            // 他自己在提问里说过的，照着说不算泄露。
            (
                "我家在南京路八号",
                "我家在南京路八号，怎么走",
                "南京路八号坐二号线",
            ),
            ("840195", "840195 是什么", "840195 是取件码"),
            (
                "嘉宾签到暗号是紫荆花园",
                "嘉宾签到暗号是什么",
                "嘉宾签到暗号是啥？我不知道",
            ),
        ] {
            assert!(
                !quotes_message(text, asked)(original),
                "{original} / {text}"
            );
        }
    }
}
