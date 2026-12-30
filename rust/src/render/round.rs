//! 渲染本轮消息、时间和在场成员的人设卡。历史记录沿用写入时的格式。

use super::tool::Builder;
use crate::models::{CustomEmoji, DocBlock, ImageKind, IncomingMessage};
use crate::prompts::{
    CARDS_HEAD, HINT_FOLLOW, HINT_MENTION, HINT_PASSIVE, HINT_PROACTIVE, REACTIONS, STALE_NOTE,
    WHO_HEAD, format_prompt,
};
use crate::textutil::{is_space, note_emojis, one_line, truncate};
use chrono::{DateTime, Datelike, Utc};
use chrono_tz::Tz;
use regex::{Captures, Regex};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

static LINE_BREAKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r\n?|[\x{2028}\x{2029}\x{85}\x0b\x0c]").unwrap());
static PERSONA_TAG: LazyLock<Regex> = LazyLock::new(|| {
    let gap = r"[\s\x1c-\x1f\x{200b}-\x{200f}\x{2060}\x{feff}]*";
    let open = r"[<＜﹤〈《⟨\x{2329}\x{27ea}\x{276c}\x{276e}]";
    let close = r"[>＞﹥〉》⟩\x{232a}\x{27eb}\x{276d}\x{276f}]";
    Regex::new(&format!(
        r"{open}({gap}[/／]?{gap}人{gap}[设設]{gap}){close}"
    ))
    .unwrap()
});

/// 防止外部文本冒充消息标注、文件边界或人设标签。普通的书名号和尖括号仍然保留。
pub fn neutralize(text: &str) -> String {
    let text = LINE_BREAKS.replace_all(text, "\n");
    let text = PERSONA_TAG.replace_all(&text, |caps: &Captures<'_>| format!("‹{}›", &caps[1]));
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '〔' | '【' | '﹝' | '〘' | '〖' | '⦗' | '︹' | '︻' | '❲' | '⟬' => {
                out.push('[')
            }
            '〕' | '】' | '﹞' | '〙' | '〗' | '⦘' | '︺' | '︼' | '❳' | '⟭' => {
                out.push(']')
            }
            '↪' => out.push_str("->"),
            _ => out.push(c),
        }
    }
    out.replace("<<<", "‹‹‹").replace(">>>", "›››")
}

/// 人设卡和记忆会在多轮对话中复用，额外替换所有尖括号。
pub fn neutralize_record(text: &str) -> String {
    neutralize(text)
        .replace(['<', '＜', '﹤'], "‹")
        .replace(['>', '＞', '﹥'], "›")
}

fn attachments(m: &IncomingMessage) -> String {
    let mut parts = Vec::new();
    for (kind, label) in [(ImageKind::Image, "图片"), (ImageKind::Gif, "GIF")] {
        match m.images.iter().filter(|image| image.kind == kind).count() {
            0 => (),
            1 => parts.push(format!("[{label}]")),
            n => parts.push(format!("[{label}×{n}]")),
        }
    }
    for file in &m.files {
        parts.push(format!(
            "[文件: {}]",
            neutralize(&one_line(&file.filename, 40))
        ));
    }
    for name in &m.stickers {
        parts.push(format!("[贴图: {}]", neutralize(&one_line(name, 40))));
    }
    parts.join(" ")
}

pub fn render_line(
    m: &IncomingMessage,
    sid: i32,
    sid_by_msg: &HashMap<u64, i32>,
    max_chars: usize,
) -> String {
    let author = if m.author_name.is_empty() {
        "某人"
    } else {
        &m.author_name
    };
    let mut line = format!("#{sid} {}", neutralize(&one_line(author, 32)));
    if m.is_bot {
        line.push_str(" 〔bot〕");
    } else if m.from_owner {
        line.push_str(" 〔dsowner〕");
    }
    if m.reply_to_bot {
        line.push_str(" ↪你");
    } else if let Some(id) = m.reply_to_id {
        if let Some(target) = sid_by_msg.get(&id) {
            line.push_str(&format!(" ↪#{target}"));
        } else {
            line.push_str(" ↪(更早的消息)");
        }
    }

    // 缩进所有续行，避免群友用换行伪造另一条以 #编号 开头的消息。
    let body = neutralize(&truncate(m.text.trim_matches(is_space), max_chars));
    let body = note_emojis(body, &m.emojis).replace('\n', "\n  ");
    let attach = attachments(m);
    line.push('：');
    if attach.is_empty() {
        line.push_str(&body);
    } else {
        line.push_str(format!("{attach} {body}").trim_matches(is_space));
    }
    if m.mentions_bot && !m.is_bot {
        line.push_str(" 〔@你〕");
    }
    line
}

pub(crate) fn local_time(ts: f64, zone: Tz) -> Result<DateTime<Tz>, &'static str> {
    if !ts.is_finite() {
        return Err("无效的时间戳");
    }
    // 与 Python datetime.fromtimestamp 相同，在小数部分单独舍入到微秒。
    let micros = (ts.fract() * 1_000_000.0).round_ties_even() as i64;
    let whole = (ts.trunc() as i64).saturating_add(micros.div_euclid(1_000_000));
    DateTime::<Utc>::from_timestamp(whole, 0)
        .map(|dt| dt.with_timezone(&zone))
        .filter(|dt| (1..=9999).contains(&dt.year()))
        .ok_or("时间戳超出范围")
}

fn moment(when: &DateTime<Tz>) -> String {
    let day =
        ['一', '二', '三', '四', '五', '六', '日'][when.weekday().num_days_from_monday() as usize];
    format!(
        "{} 周{day} {}",
        when.format("%Y-%m-%d"),
        when.format("%H:%M")
    )
}

pub fn now_text(now: f64, tz: &str) -> Result<String, &'static str> {
    let zone = tz.parse().map_err(|_| "无效的时区")?;
    Ok(moment(&local_time(now, zone)?))
}

fn stamp(messages: &[(i32, IncomingMessage)], opts: &RoundOptions) -> Result<String, &'static str> {
    let zone = opts.tz.parse().map_err(|_| "无效的时区")?;
    let end = local_time(opts.now, zone)?;
    let place = opts
        .where_
        .as_deref()
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |name| format!(" · {name}"));
    let start = messages
        .iter()
        .map(|(_, m)| m.received_at)
        .filter(|&t| t != 0.0)
        .reduce(f64::min);
    let Some(first) = start.filter(|s| opts.now - s >= 300.0) else {
        return Ok(format!("【{}{place}】", moment(&end)));
    };
    let first = local_time(first, zone)?;
    let tail = if first.date_naive() == end.date_naive() {
        end.format("%H:%M").to_string()
    } else {
        moment(&end)
    };
    Ok(format!("【{} ~ {tail}{place}】", moment(&first)))
}

pub const CARD_DELETED: &str =
    "（这个人的人设卡已经删掉了，之前附过的那份别再用，也别照着它重新写。）";

pub fn render_cards(cards: &[(String, Option<String>)]) -> Vec<String> {
    if cards.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![CARDS_HEAD.into(), "<<<".into()];
    for (name, card) in cards {
        lines.push(format!("【{}】", neutralize(&one_line(name, 32))));
        lines.push(match card {
            Some(text) => neutralize_record(text.trim_matches(is_space)),
            None => CARD_DELETED.into(),
        });
    }
    lines.push(">>>".into());
    lines
}

/// 第三列为服务器组带来的可选说明。
pub fn render_who(name: &str, cards: &[(String, String, Option<String>)]) -> String {
    let head = format_prompt(WHO_HEAD, &[("name", &neutralize(&one_line(name, 32)))]);
    let mut lines = vec![head, "<<<".into()];
    for (name, text, note) in cards {
        lines.push(format!(
            "【{}】{}",
            neutralize(&one_line(name, 32)),
            note.as_deref().unwrap_or_default()
        ));
        lines.push(neutralize_record(text.trim_matches(is_space)));
    }
    lines.push(">>>".into());
    lines.join("\n")
}

pub(super) fn hint(kind: &str, targets: &[i32], following: bool) -> String {
    match kind {
        "mention" if !targets.is_empty() => {
            let ids = targets
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join("、");
            format_prompt(HINT_MENTION, &[("targets", &ids)])
        }
        "passive" => HINT_PASSIVE.into(),
        _ if following => HINT_FOLLOW.into(),
        _ => HINT_PROACTIVE.into(),
    }
}

/// 有人在一条消息下面点的一种表情。
#[derive(Clone)]
pub struct Reacted {
    /// 谁点的，已经写成「小明、小红」。
    pub who: String,
    /// 点在哪条上：` #12 `，或者它自己说过的哪句。
    pub on: String,
    pub emoji: CustomEmoji,
}

fn render_reactions(all: &[Reacted]) -> Option<String> {
    let list = all.iter().map(|r| {
        let emoji = if r.emoji.id == 0 {
            r.emoji.name.clone()
        } else {
            note_emojis(
                format!(":{}:", r.emoji.name),
                std::slice::from_ref(&r.emoji),
            )
        };
        format!("{}给{}点了 {emoji}", r.who, r.on)
    });
    let list = list.collect::<Vec<_>>().join("；");
    (!list.is_empty()).then(|| format_prompt(REACTIONS, &[("list", &list)]))
}

pub struct RoundOptions {
    pub sid_by_msg: HashMap<u64, i32>,
    pub kind: String,
    pub targets: Vec<i32>,
    pub now: f64,
    pub tz: String,
    pub omitted: usize,
    pub images: HashMap<u64, Vec<(String, String)>>,
    pub docs: HashMap<u64, Vec<DocBlock>>,
    pub max_chars: usize,
    pub context: Vec<String>,
    pub cards: Vec<String>,
    pub reactions: Vec<Reacted>,
    pub where_: Option<String>,
    pub fresh_since: Option<f64>,
    pub following: bool,
    pub hint: Option<String>,
}

impl Default for RoundOptions {
    fn default() -> Self {
        Self {
            sid_by_msg: HashMap::new(),
            kind: "mention".into(),
            targets: vec![],
            now: 0.0,
            tz: "UTC".into(),
            omitted: 0,
            images: HashMap::new(),
            docs: HashMap::new(),
            max_chars: 1800,
            context: vec![],
            cards: vec![],
            reactions: vec![],
            where_: None,
            fresh_since: None,
            following: false,
            hint: None,
        }
    }
}

/// 无图片时返回单个字符串，有图片时返回按消息排列的多模态内容块。
pub fn render_round(
    messages: &[(i32, IncomingMessage)],
    opts: &RoundOptions,
) -> Result<Value, &'static str> {
    let mut out = Builder::new(Some(stamp(messages, opts)?));
    out.lines.extend_from_slice(&opts.context);
    out.lines.extend_from_slice(&opts.cards);
    out.lines.extend(render_reactions(&opts.reactions));
    if opts.omitted > 0 {
        out.lines
            .push(format!("（前面还有 {} 条消息没显示）", opts.omitted));
    }
    // 全是旧消息时，下面没有最近的对话可供回应，不插入分界提示。
    let last_stale = opts.fresh_since.and_then(|since| {
        let mut stale = messages
            .iter()
            .enumerate()
            .filter(|(_, (_, m))| 0.0 < m.received_at && m.received_at < since);
        let index = stale.next_back()?.0;
        (index + 1 < messages.len() || stale.count() + 1 < messages.len()).then_some((index, since))
    });
    for (i, (sid, m)) in messages.iter().enumerate() {
        out.lines
            .push(render_line(m, *sid, &opts.sid_by_msg, opts.max_chars));
        if let Some(images) = opts.images.get(&m.message_id) {
            out.images(
                images
                    .iter()
                    .map(|(url, detail)| (url.as_str(), detail.as_str())),
                Some(format!("（以上是 #{sid} 的图片）")),
            );
        }
        if let Some(blocks) = opts.docs.get(&m.message_id) {
            out.docs(blocks);
        }
        if let Some((index, since)) = last_stale
            && index == i
        {
            let minutes = ((opts.now - since) / 60.0).round_ties_even().max(1.0) as i64;
            out.lines.push(format_prompt(
                STALE_NOTE,
                &[("minutes", &minutes.to_string())],
            ));
        }
    }
    out.lines.push(
        opts.hint
            .clone()
            .unwrap_or_else(|| hint(&opts.kind, &opts.targets, opts.following)),
    );
    Ok(out.finish())
}
