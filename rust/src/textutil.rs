//! Discord 文本清理、分段、打字延迟和人设卡照念检查。

mod emoji;
mod quotes;

pub use emoji::{
    can_react, clean_custom_emoji, custom_emojis, note_emojis, render_custom_emoji,
    strip_emoji_notes,
};
pub use quotes::{
    QUOTE_GRAM, QUOTE_MIN, QUOTE_RUN, QUOTE_TOTAL, Said, quote_tokens, quoted_cards, quotes_card,
    touches_card,
};
pub(crate) use quotes::{message_tokens, names_secret, recognizable, simplified};

pub const DISCORD_LIMIT: usize = 2000;
pub(crate) const FENCE: &str = "```";
const CLOSING: &str = "\n```";

// Python 的 str.strip() 和正则中的空白还包括这四个控制字符。
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

// 数字间的下划线和全角数字也是 Python 接受的数字写法。
// 不对一般字符串做 NFKC，避免误把 ① 或 ² 当成数字。
pub(crate) fn normalize_number(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut after_separator = false;
    for ch in s.trim_matches(is_space).chars() {
        let c = match ch {
            '０'..='９' => char::from(b'0' + (ch as u32 - '０' as u32) as u8),
            _ => ch,
        };
        if after_separator && !c.is_ascii_digit() {
            return None;
        }
        after_separator = c == '_';
        if after_separator {
            if !out.as_bytes().last().is_some_and(u8::is_ascii_digit) {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    (!after_separator).then_some(out)
}

/// 提取行首的围栏与语言名。过长的连续文字更可能是代码正文。
fn opening_marker(line: &str) -> Option<&str> {
    let line = line.trim_start_matches(is_space);
    let rest = line.strip_prefix(FENCE)?;
    let language = rest.split(is_space).next().unwrap_or_default();
    Some(if language.chars().count() <= 32 {
        &line[..FENCE.len() + language.len()]
    } else {
        FENCE
    })
}

fn emit(chunks: &mut Vec<String>, lines: &[&str], fence: Option<&str>, last: bool) {
    // 单独的重开标记不构成一条消息。
    if lines.is_empty() || (lines.len() == 1 && Some(lines[0]) == fence) {
        return;
    }
    let mut body = lines.join("\n");
    if !last && fence.is_some() {
        body.push_str(CLOSING);
    }
    if !body.trim_matches(is_space).is_empty() {
        chunks.push(body);
    }
}

/// 优先保留整行，超长行按 Unicode 码点切分。跨消息的代码块补上闭合和重开标记。
/// 发送到 Discord 时使用 [DISCORD_LIMIT]。此处只分段，整轮条数由动作层控制。
pub fn split_for_discord(text: &str, limit: usize) -> Vec<String> {
    let text = text.trim_matches(is_space);
    if text.is_empty() {
        return Vec::new();
    }
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }

    let budget = if text.contains(FENCE) {
        limit.saturating_sub(CLOSING.chars().count())
    } else {
        limit
    };
    let mut chunks = Vec::new();
    let mut lines = Vec::new();
    let mut size = 0;
    let mut fence: Option<&str> = None;

    // 只切 LF，行尾的 CR 也参与计数。切分完原始行后才切换围栏状态。
    for raw in text.split('\n') {
        let marker_len = fence.map_or(0, |marker| marker.chars().count());
        let prefix = marker_len + usize::from(fence.is_some());
        let width = budget.saturating_sub(prefix).max(1);

        // 在字符边界取切片，空行也要产生一个片段。
        let ends = raw.char_indices().step_by(width).skip(1).map(|(i, _)| i);
        let mut start = 0;
        for end in ends.chain(std::iter::once(raw.len())) {
            let piece = &raw[start..end];
            let len = piece.chars().count();
            if !lines.is_empty() && size + 1 + len > budget {
                emit(&mut chunks, &lines, fence, false);
                lines.clear();
                lines.extend(fence);
                size = marker_len;
            }
            size += usize::from(!lines.is_empty()) + len;
            lines.push(piece);
            start = end;
        }
        if let Some(marker) = opening_marker(raw) {
            fence = if fence.is_some() { None } else { Some(marker) };
        }
    }
    // 最后一段保持模型原文，不额外修复未闭合的代码块。
    emit(&mut chunks, &lines, fence, true);
    chunks
}

/// 切成最多 count 条，给没有代码块的文字用。每条至少装半满，尽量断在换行处，其次句子结尾，
/// 再其次空白，都放不下才从中间断。太长、怎么切都放不下时会超出 count，由调用方截掉。
pub fn split_tight(text: &str, limit: usize, count: usize) -> Vec<String> {
    const ENDS: &str = "。！？!?；;…～~";
    const QUOTES: &str = "”’」』）)】》\"";
    let mut rest = text.trim_matches(is_space);
    let mut chunks = Vec::new();
    loop {
        let size = rest.chars().count();
        if size <= limit {
            chunks.extend((size > 0).then(|| rest.to_owned()));
            return chunks;
        }
        // 断得太早，剩下的就放不进后面几条了。
        let later = count.saturating_sub(chunks.len() + 1) * limit;
        let least = size.saturating_sub(later).clamp(limit.div_ceil(2), limit);
        let window: Vec<_> = rest.char_indices().take(limit + 1).collect();
        let mut ended = false;
        let mut best = (0, 0);
        for n in 1..=limit {
            let (before, after) = (window[n - 1].1, window[n].1);
            ended = ENDS.contains(before) || (ended && QUOTES.contains(before));
            let sentence = (ended && !ENDS.contains(after) && !QUOTES.contains(after))
                || (before == '.' && is_space(after));
            let rank = match after {
                '\n' => 3,
                _ if sentence => 2,
                _ if is_space(after) => 1,
                _ => 0,
            };
            if n >= least {
                best = best.max((rank, n));
            }
        }
        let (chunk, left) = rest.split_at(window[best.1].0);
        chunks.push(chunk.trim_end_matches(is_space).to_owned());
        rest = left.trim_start_matches(is_space);
    }
}

/// Rust 的字符串在构造时已经保证 UTF-8 有效，不可能含有未配对的代理字符。
pub fn clean_text(text: &str) -> &str {
    text
}

/// 合并连续空白。省略号占一个字符。
pub fn one_line(text: &str, limit: usize) -> String {
    let mut line = text
        .split(is_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some((cut, _)) = line.char_indices().nth(limit) {
        // limit 为 0 时只去掉最后一个字符。
        if limit != 0 {
            line.truncate(cut);
        }
        line.pop();
        line.push('…');
    }
    line
}

/// 与 one_line 不同，这里的提示语不计入 limit。
pub fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…（太长，后面省略）", &text[..end]),
        None => text.to_owned(),
    }
}

/// 歌名、频道名之类外面来的文字，发到 Discord 之前转义 Markdown，拆开 @，不会变成加粗、剧透或提醒所有人。
pub fn discord_safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']' | '<'
        ) {
            out.push('\\');
        }
        out.push(c);
        if c == '@' {
            out.push('\u{200b}');
        }
    }
    out
}

pub fn typing_delay(text: &str, cps: f64, low: f64, high: f64) -> f64 {
    typing_delay_with_factor(text, cps, low, high, rand::random_range(0.8..=1.2))
}

/// 随机系数由外面给，测试时结果就是固定的。
pub fn typing_delay_with_factor(text: &str, cps: f64, low: f64, high: f64, factor: f64) -> f64 {
    let seconds = text.chars().count() as f64 / cps.max(0.1) * factor;
    low.max(high.min(seconds))
}
