//! 删除与自动补全共用的队列编号、曲目匹配。一次请求内始终按最初的编号定位。
use super::{Room, Track, library::Query};
use crate::{actions::Removal, textutil::one_line};
use regex::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

const GONE: &str = "这首已经不在队列里了（可能刚放完，或者被删了）";

fn chinese_num(s: &str) -> Option<i32> {
    let digit = |s: &str| {
        Some(match s {
            "一" => 1,
            "二" | "两" => 2,
            "三" => 3,
            "四" => 4,
            "五" => 5,
            "六" => 6,
            "七" => 7,
            "八" => 8,
            "九" => 9,
            _ => return None,
        })
    };
    let Some((tens, ones)) = s.split_once('十') else {
        return digit(s);
    };
    let tens = if tens.is_empty() { 1 } else { digit(tens)? };
    let ones = if ones.is_empty() { 0 } else { digit(ones)? };
    Some(tens * 10 + ones)
}

/// 返回负数代表倒数。标题含有数字时，除非整段都是位置，否则按标题匹配。
pub fn positions(text: &str) -> Option<Vec<i32>> {
    static PARTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s,、;/]+|和|跟|还有|以及").unwrap());
    static RANGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^第?([0-9]{1,4})[首号]?[-~—–到至]第?([0-9]{1,4})[首号]?$").unwrap()
    });
    static ONE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^#?第?(-?[0-9]{1,4})[首号.]?$").unwrap());
    let mut compact = String::new();
    let mut previous = ' ';
    for c in text.trim().nfkc() {
        if !c.is_whitespace() {
            if previous == ' '
                && !compact.is_empty()
                && !compact.ends_with(['第', '-', '~', '—', '–', '到', '至'])
                && !"首号-~—–到至".contains(c)
            {
                compact.push(' ');
            }
            compact.push(c)
        }
        previous = c;
    }
    let mut out = vec![];
    for item in PARTS.split(&compact).filter(|s| !s.is_empty()) {
        if matches!(
            item,
            "最后" | "最后一首" | "最后那首" | "最后面那首" | "倒数第一首"
        ) || item.eq_ignore_ascii_case("last")
        {
            out.push(-1)
        } else if let Some(cap) = RANGE.captures(item) {
            let a = cap[1].parse::<i32>().ok()?;
            let b = cap[2].parse::<i32>().ok()?;
            if a.min(b) < 1 || a.abs_diff(b) >= 100 {
                return None;
            }
            out.extend(a.min(b)..=a.max(b));
        } else if let Some(cap) = ONE.captures(item) {
            out.push(cap[1].parse().ok()?);
        } else {
            let raw = item.strip_prefix('第').unwrap_or(item);
            let number = raw.strip_suffix(['首', '号']).unwrap_or(raw);
            if number == item {
                return None;
            }
            out.push(chinese_num(number)?);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn position(n: i32, len: usize) -> i64 {
    if n < 0 {
        len as i64 + i64::from(n) + 1
    } else {
        i64::from(n)
    }
}

#[derive(Default)]
pub(super) struct Round {
    initial: Option<Track>,
    queue: Vec<Track>,
    added: Vec<Track>,
    failed: bool,
}
impl Round {
    pub fn snapshot(room: Option<&Room>) -> Self {
        let mut round = Self::default();
        if let Some(g) = room {
            round.initial = g.current.clone();
            round.queue.extend(g.queue.iter().cloned());
        }
        round
    }
    pub fn played(&mut self, track: Option<&Track>) {
        self.failed = track.is_none();
        if let Some(t) = track {
            self.added.push(t.clone());
        }
    }
    pub fn playing(&self) -> Option<u64> {
        self.initial
            .as_ref()
            .or(self.queue.first())
            .map(|t| t.serial)
    }
    pub fn queued(&self) -> Vec<u64> {
        self.queue.iter().map(|t| t.serial).collect()
    }
    fn seen(&self) -> impl Iterator<Item = &Track> {
        self.initial
            .iter()
            .chain(self.queue.iter())
            .chain(self.added.iter())
    }
    fn by_title(&self, room: &Room, user: u64, q: &str, numeric: bool) -> Result<u64, String> {
        let query = Query::new(q);
        let mut found = self
            .seen()
            .filter(|t| (!numeric || !room.is_current(t.serial)) && query.matches(&t.song));
        let Some(first) = found.next() else {
            return Err(format!("队列里没有对得上「{}」的歌", one_line(q, 30)));
        };
        let mut latest = first;
        let mut same = true;
        let mut mine = vec![];
        for t in std::iter::once(first).chain(found) {
            if t.user == user {
                mine.push(t.serial)
            }
            if first.song.file != t.song.file {
                same = false
            }
            if latest.serial < t.serial {
                latest = t
            }
        }
        if same {
            Ok(latest.serial)
        } else if let [id] = mine.as_slice() {
            Ok(*id)
        } else {
            Err(format!(
                "有好几首对得上「{}」，说一下是第几首",
                one_line(q, 30)
            ))
        }
    }

    pub fn select(
        &self,
        room: &Room,
        user: u64,
        which: &Removal,
    ) -> Result<(Vec<u64>, String), String> {
        let target = match which {
            Removal::Latest => "",
            Removal::Index(_) => "",
            Removal::Query(q) => q.trim(),
        };
        let numbers = match which {
            Removal::Index(i) => Some(vec![*i]),
            _ => positions(target),
        };
        let serial = if target.is_empty() && numbers.is_none() {
            if self.failed {
                return Err("这次点的歌没点上，没有要删的".into());
            }
            self.seen()
                .filter(|t| t.user == user)
                .map(|t| t.serial)
                .max()
                .ok_or("队列里没有你点的歌，说一下要删第几首或者歌名")?
        } else if let Some(id) = target.strip_prefix("id:") {
            id.parse::<u64>().map_err(|_| GONE)?
        } else if let Some(numbers) = numbers {
            let len = self.queue.len();
            let mut ids = vec![];
            let mut missing = vec![];
            let mut gone = false;
            for n in numbers {
                let n = position(n, len);
                if n < 1 || n > len as i64 {
                    missing.push(n);
                    continue;
                }
                let serial = self.queue[n as usize - 1].serial;
                if room.contains(serial) {
                    ids.push(serial)
                } else {
                    gone = true
                }
            }
            if ids.is_empty()
                && !gone
                && matches!(which, Removal::Query(_))
                && target.len() >= 3
                && target.bytes().all(|b| b.is_ascii_digit())
                && {
                    let query = Query::new(target);
                    self.seen()
                        .any(|t| !room.is_current(t.serial) && query.matches(&t.song))
                }
            {
                self.by_title(room, user, target, true)?
            } else {
                let mut notes = vec![];
                if gone {
                    notes.push(GONE.to_owned())
                }
                if !missing.is_empty() {
                    notes.push(if len == 0 {
                        "后面没有排着的歌了（正在放的这首要用切歌）".into()
                    } else if missing.iter().any(|n| *n < 1) {
                        "编号从 1 开始（1 是下一首，正在放的这首要用切歌）".into()
                    } else {
                        format!(
                            "队列里只有 {len} 首，没有第 {} 首",
                            missing
                                .iter()
                                .take(5)
                                .map(i64::to_string)
                                .collect::<Vec<_>>()
                                .join("、")
                        )
                    })
                }
                let reason = notes.join("；");
                return if ids.is_empty() {
                    Err(reason)
                } else {
                    Ok((ids, reason))
                };
            }
        } else {
            self.by_title(room, user, target, false)?
        };
        if room.contains(serial) {
            Ok((vec![serial], String::new()))
        } else {
            Err(GONE.into())
        }
    }
}

pub(super) fn choices(g: &Room, typed: &str) -> Vec<(String, String)> {
    let typed = typed.trim();
    let prefix = match positions(typed) {
        Some(numbers) if numbers.len() != 1 => return vec![],
        Some(numbers) => Some(position(numbers[0], g.queue.len()).to_string()),
        _ => None,
    };
    let query = Query::new(typed);
    g.current
        .iter()
        .map(|t| (0, t))
        .chain(g.queue.iter().enumerate().map(|(i, t)| (i + 1, t)))
        .filter_map(|(n, t)| {
            if let Some(prefix) = &prefix {
                if n == 0 || !n.to_string().starts_with(prefix) {
                    return None;
                }
            } else if !query.key.is_empty()
                && !t.song.key.contains(&query.key)
                && !query.matches(&t.song)
            {
                return None;
            }
            let head = if n == 0 {
                "正在放：".into()
            } else {
                format!("{n}. ")
            };
            Some((
                format!("{head}{}", one_line(&t.song.title, 70)),
                format!("id:{}", t.serial),
            ))
        })
        .take(25)
        .collect()
}
