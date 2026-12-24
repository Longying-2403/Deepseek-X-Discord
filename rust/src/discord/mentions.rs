//! 只用已核实的频道和发言人构建名字索引。模型文本中的 ID 不能授予提醒权限。
use crate::{
    render::neutralize,
    textutil::{DISCORD_LIMIT, one_line},
};
use caseless::Caseless;
use regex::Regex;
use std::{
    cell::Cell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::LazyLock,
};

#[cfg(test)]
mod tests;

// 保留代码、链接、原始 Discord 标记。对未闭合的代码围栏也不做替换。
static SKIP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\x60{3}(?s:.*?)(?:\x60{3}|\z)",
        r"|\x60[^\x60\n]*(?:\x60|\n|\z)",
        r"|(?:https?://|www\.|(?:[a-z0-9-]+\.)+[a-z]{2,}/)\S*",
        r"|<[@#][!&]?[0-9]+>|‹[@#][!&]?[0-9]+›",
    ))
    .unwrap()
});
static BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"「([^」\n]{1,100})」(?:服务器的\s*(?:帖子「[^」\n]*」\s*[（(]在\s*)?)?\s*\z")
        .unwrap()
});
static AFTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[）)]\s*)?[（(]「([^」\n]{1,100})」服务器[）)]").unwrap());

// 模型给出的原生标记不能指定一个用户、身份组或频道。保留代码示例和 URL。
pub(super) fn neutralize_ids(text: &mut String) {
    if !text.contains("<@") && !text.contains("<#") {
        return;
    }
    *text = SKIP
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let token = &caps[0];
            if token.starts_with('<') {
                format!("‹{}›", &token[1..token.len() - 1])
            } else {
                token.to_owned()
            }
        })
        .into_owned();
}

#[derive(Default)]
pub(super) struct Names {
    // None 表示这个名字不能唯一定位，不能再退回到更短的名字。
    ids: HashMap<String, Option<u64>>,
    max_len: usize,
}

impl Names {
    pub fn add(&mut self, name: &str, id: u64) {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let shown = neutralize(&one_line(&name, 32));
        for raw in [name, shown] {
            let n = raw.chars().count();
            if !(1..=100).contains(&n) || raw.chars().all(char::is_numeric) {
                continue;
            }
            let key: String = raw.chars().default_case_fold().collect();
            if matches!(key.split_whitespace().next(), Some("everyone" | "here")) {
                continue;
            }
            self.max_len = self.max_len.max(n);
            self.ids
                .entry(key)
                .and_modify(|value| {
                    if *value != Some(id) {
                        *value = None;
                    }
                })
                .or_insert(Some(id));
        }
    }

    /// 并入更早说过话的、只有人设卡的人。同一个名字以刚说过话的那位为准，
    /// 更早那批里就分不清是谁的，仍然不 @。
    pub fn fall_back(&mut self, older: Self) {
        for (name, id) in older.ids {
            self.max_len = self.max_len.max(name.chars().count());
            self.ids.entry(name).or_insert(id);
        }
    }

    fn longest(&self, rest: &str) -> Option<(usize, u64)> {
        let mut found = None;
        let mut key = String::new();
        for (i, c) in rest.char_indices().take(self.max_len) {
            key.extend(std::iter::once(c).default_case_fold());
            let end = i + c.len_utf8();
            if rest[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            if let Some(id) = self.ids.get(&key) {
                found = id.map(|id| (end, id));
            }
        }
        found
    }
}

#[derive(Default)]
pub(super) struct Directory {
    pub people: Names,
    pub channels: Names,
}

impl Directory {
    pub fn link(&self, text: &str, server: &str) -> Option<(String, Vec<u64>)> {
        let mut output = String::new();
        let mut users = Vec::new();
        let mut offset = 0;
        for skip in SKIP.find_iter(text) {
            self.plain(&text[offset..skip.start()], server, &mut output, &mut users);
            output.push_str(skip.as_str());
            offset = skip.end();
        }
        self.plain(&text[offset..], server, &mut output, &mut users);
        (text != output && output.chars().count() <= DISCORD_LIMIT).then_some((output, users))
    }

    fn plain(&self, text: &str, server: &str, out: &mut String, users: &mut Vec<u64>) {
        let mut end = 0;
        for (i, c) in text.match_indices(['@', '＠', '#', '＃']) {
            if i < end
                || text[..i].ends_with(|p: char| {
                    p.is_ascii_alphanumeric() || matches!(p, '_' | '/' | '\\' | '<')
                })
            {
                continue;
            }
            let person = matches!(c, "@" | "＠");
            let names = if person { &self.people } else { &self.channels };
            let start = i + c.len();
            let Some((len, id)) = names.longest(&text[start..]) else {
                continue;
            };
            let next = start + len;
            // 避免把近况里的「其他服」#同名频道误指向本服。
            if BEFORE
                .captures(&text[..i])
                .or_else(|| AFTER.captures(&text[next..]))
                .is_some_and(|label| label[1] != *server)
            {
                continue;
            }
            out.push_str(&text[end..i]);
            if person {
                out.push_str(&format!("<@{id}>"));
                if !users.contains(&id) {
                    users.push(id);
                }
            } else {
                out.push_str(&format!("<#{id}>"));
            }
            end = next;
        }
        out.push_str(&text[end..]);
    }
}

const WINDOW: f64 = 600.;
const COOLDOWN: f64 = 300.;
const GUILD_LIMIT: usize = 10;

struct Entry {
    user: u64,
    at: f64,
    cancelled: Rc<Cell<bool>>,
}

#[derive(Default)]
pub(super) struct Limits(HashMap<u64, VecDeque<Entry>>);

impl Limits {
    // 提交前占用名额，防止并发回复重复提醒。只有确认未发出的请求可以退回。
    pub fn reserve(
        &mut self,
        guild: u64,
        users: &mut Vec<u64>,
        remaining: usize,
        now: f64,
    ) -> Rc<Cell<bool>> {
        let cancelled = Rc::new(Cell::new(false));
        if remaining == 0 || users.is_empty() {
            users.clear();
            return cancelled;
        }
        let events = self.0.entry(guild).or_default();
        events.retain(|e| now - e.at < WINDOW && !e.cancelled.get());
        let mut left = remaining;
        users.retain(|user| {
            if left == 0
                || events.len() >= GUILD_LIMIT
                || events
                    .iter()
                    .any(|e| e.user == *user && now - e.at < COOLDOWN)
            {
                return false;
            }
            events.push_back(Entry {
                user: *user,
                at: now,
                cancelled: cancelled.clone(),
            });
            left -= 1;
            true
        });
        cancelled
    }

    pub fn prune(&mut self, now: f64) {
        self.0
            .retain(|_, events| events.back().is_some_and(|e| now - e.at < WINDOW));
    }
}
