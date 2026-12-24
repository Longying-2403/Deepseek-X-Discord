//! 卡片原文不得转存至其他人的卡、公开回话或可见的记忆条目。
use crate::textutil::{Said, quoted_cards, quotes_card, touches_card};

pub fn copies_card(text: &str, others: &[String], mine: &[String], said: &[String]) -> bool {
    if others.is_empty() || text.is_empty() {
        return false;
    }
    let others: Vec<_> = others.iter().map(String::as_str).collect();
    let shared = quoted_cards(&mine.join("\n"), &others, &Said::default());
    let plain: Vec<_> = others
        .iter()
        .copied()
        .filter(|s| !shared.contains(s))
        .collect();
    let public = Said::new(|| said);
    quotes_card(text, &plain, &public) || quotes_card(text, &shared, &public.plus(mine))
}

/// 同一张卡拆成若干条记忆也要拦截。已有的旧记录不影响其他卡的保护。
pub fn screen_texts(
    base: &[String],
    texts: &[Option<&str>],
    cards: &[String],
    said: &[String],
) -> Vec<bool> {
    if cards.is_empty() || texts.iter().all(|s| s.is_none_or(str::is_empty)) {
        return vec![true; texts.len()];
    }
    let cards: Vec<_> = cards.iter().map(String::as_str).collect();
    let public = Said::new(|| said);
    let mut joined = base.join("\n");
    let stale = quoted_cards(&joined, &cards, &public);
    let fresh: Vec<_> = cards
        .iter()
        .copied()
        .filter(|s| !stale.contains(s))
        .collect();
    let old = public.plus(base);
    texts
        .iter()
        .map(|text| {
            let Some(text) = text.filter(|s| !s.is_empty()) else {
                return true;
            };
            if !stale.is_empty() && touches_card(text, &stale, &old) {
                return false;
            }
            let size = joined.len();
            joined.push('\n');
            joined.push_str(text);
            if !fresh.is_empty() && quotes_card(&joined, &fresh, &public) {
                joined.truncate(size);
                return false;
            }
            true
        })
        .collect()
}
