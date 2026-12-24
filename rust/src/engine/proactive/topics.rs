//! 只准备兴趣提取与搜索参数。外部服务由接入层调用，搜索失败沿用普通问候。
use super::{Policy, Schedule, index, percentile};
use crate::{
    actions::Action,
    models::{ChatMessage, IncomingMessage, Role},
    prompts::{
        BUBBLE_PICK, BUBBLE_SHARED, BUBBLE_TOPICS_KNOWN, BUBBLE_TOPICS_SYSTEM, REACH_PICK,
        REACH_TOPICS_PRIVATE, format_prompt,
    },
    render::{assistant_text, neutralize, review_text},
    store::chat::Conversation,
    textutil::{is_space, one_line},
};
use caseless::Caseless;
use chrono::Days;
use regex::Regex;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

const ASK_TOPICS: usize = 3;

pub(super) fn remember_links(p: &Policy<'_>, actions: &[Action], now: f64) -> Result<()> {
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"https?://[^\s\x1c-\x1f<>]+").unwrap());
    let mut links = Vec::new();
    for action in actions {
        if let Action::Reply { messages, .. } = action {
            for msg in messages {
                links.extend(LINK.find_iter(msg).map(|m| {
                    m.as_str().trim_end_matches(|c: char| {
                        "。，、；：！？）》」』)]>,.;:!?\"'".contains(c)
                    })
                }));
            }
        }
    }
    if !links.is_empty() {
        p.store.add_bubble_links(p.channel, &links, now, 100)?;
    }
    Ok(())
}

fn clean_topic(raw: &str) -> String {
    let words = raw
        .split(is_space)
        .filter(|word| {
            let word = word.to_ascii_lowercase();
            !["site:", "-site:", "after:", "before:"]
                .iter()
                .any(|syntax| word.starts_with(syntax))
        })
        .collect::<Vec<_>>()
        .join(" ");
    one_line(&words, 40).trim_matches(is_space).to_owned()
}

fn folded(s: &str) -> String {
    s.chars().default_case_fold().collect()
}

pub fn parse_topics(raw: &str) -> Vec<String> {
    let Ok(obj) = serde_json::from_str::<Value>(raw) else {
        return vec![];
    };
    let mut seen = HashSet::new();
    obj["topics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(clean_topic)
        .filter(|topic| !topic.is_empty() && seen.insert(folded(topic)))
        .take(ASK_TOPICS)
        .collect()
}

pub struct SearchPlan {
    pub topic: String,
    pub queries: Vec<String>,
}

impl Schedule {
    /// 由引擎先判断全局暂停、搜索权限和预算。
    pub fn scout_ready(&self, p: &Policy<'_>, now: f64) -> Result<bool> {
        Ok(self.unseen >= 4
            && now - self.last_activity_at >= 600.
            && now - self.scout_at >= 3600.
            && p.can_scout()?)
    }

    /// 只读取当前频道自己的发言。连通组、跨频道的记录及附件正文不作为提取兴趣的输入。
    pub fn scout_prompt(
        &mut self,
        p: &Policy<'_>,
        conv: &Conversation,
        bot_name: &str,
        batch: &[IncomingMessage],
        now: f64,
    ) -> Result<Option<Vec<ChatMessage>>> {
        if conv.channel_id != p.channel || !p.can_scout()? {
            return Ok(None);
        }
        self.scout_at = now;
        self.unseen = 0;
        let mut lines = Vec::new();
        for turn in &conv.turns[conv.turns.len().saturating_sub(60)..] {
            if turn.role == "user" {
                lines.extend(review_text(&turn.content));
            } else if turn.role == "assistant" {
                let raw = turn
                    .content
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| turn.content.to_string());
                let said = assistant_text(&raw, bot_name);
                if !said.is_empty() {
                    lines.push(said);
                }
            }
        }
        for m in batch.iter().filter(|m| {
            !m.is_bot && !m.text.is_empty() && i64::try_from(m.channel_id) == Ok(p.channel)
        }) {
            let name = if m.author_name.is_empty() {
                "某人"
            } else {
                &m.author_name
            };
            lines.push(format!(
                "{}：{}",
                neutralize(&one_line(name, 30)),
                neutralize(&one_line(&m.text, 300))
            ));
        }
        let chat = lines.join("\n");
        let chat = chat
            .char_indices()
            .rev()
            .nth(5999)
            .map_or(chat.as_str(), |(start, _)| &chat[start..]);
        let summary = conv.summary.as_deref().unwrap_or_default();
        if chat.trim_matches(is_space).is_empty() && summary.is_empty() {
            return Ok(None);
        }
        let topics = p
            .store
            .interests(p.channel)?
            .into_iter()
            .filter(|(_, k, _, _)| k != "blocked")
            .take(20)
            .map(|(t, _, _, _)| neutralize(&one_line(&t, 40)))
            .collect::<Vec<_>>();
        let known = if topics.is_empty() {
            String::new()
        } else {
            format_prompt(BUBBLE_TOPICS_KNOWN, &[("topics", &topics.join("、"))])
        };
        let system = format_prompt(
            BUBBLE_TOPICS_SYSTEM,
            &[
                ("name", bot_name),
                ("limit", &ASK_TOPICS.to_string()),
                ("known", &known),
                ("private", if p.private { REACH_TOPICS_PRIVATE } else { "" }),
            ],
        );
        let summary = if summary.is_empty() {
            "（无）"
        } else {
            summary
        };
        let chat = if chat.is_empty() { "（无）" } else { chat };
        Ok(Some(vec![
            ChatMessage::new(Role::System, system),
            ChatMessage::new(
                Role::User,
                format!("【更早的摘要】\n{summary}\n\n【聊天记录】\n{chat}"),
            ),
        ]))
    }

    pub fn needs_topics(&self, p: &Policy<'_>) -> Result<bool> {
        if !p.can_scout()? {
            return Ok(false);
        }
        Ok(self.unseen > 0
            || !p
                .store
                .interests(p.channel)?
                .iter()
                .any(|(_, kind, _, _)| kind != "blocked"))
    }

    pub fn with_search(
        &self,
        p: &Policy<'_>,
        dm_with: Option<&str>,
        now: f64,
        topic: &str,
        section: &str,
    ) -> Result<String> {
        if section.is_empty() || !p.can_scout()? {
            return Ok(self.greeting(p, dm_with, now));
        }
        let links = p.store.bubble_links(p.channel, 8)?;
        let shared = if links.is_empty() {
            String::new()
        } else {
            format_prompt(BUBBLE_SHARED, &[("links", &links.join("、"))])
        };
        let pick = format_prompt(
            if p.private { REACH_PICK } else { BUBBLE_PICK },
            &[
                ("topic", &neutralize(&one_line(topic, 40))),
                ("shared", &shared),
            ],
        );
        Ok(format!("{section}\n{}", self.note(p, dm_with, now, &pick)))
    }
}

impl Policy<'_> {
    fn can_scout(&self) -> Result<bool> {
        Ok(self.bubble_on()
            && self.daily_search_limit > 0
            && self.store.sync_of(self.channel)?.is_none())
    }

    pub fn note_topics(&self, raw: &str, now: f64) -> Result<()> {
        let topics = parse_topics(raw);
        if !topics.is_empty() && self.can_scout()? {
            self.store.note_interests(
                self.channel,
                &topics,
                now,
                self.cfg.engine.bubble_max_topics,
            )?;
        }
        Ok(())
    }

    pub fn wants_news(&self, guild: i64, now: f64, roll: f64) -> Result<bool> {
        let share = if self.private {
            self.cfg.engine.reach_search_share
        } else {
            1. - self.cfg.engine.bubble_greet_share
        };
        if percentile(roll) >= share || !self.can_scout()? {
            return Ok(false);
        }
        let day = self.local(now)?.date_naive().to_string();
        Ok(self.store.count_usage(&day, guild, "search")? < self.daily_search_limit)
    }

    /// 已核对搜索权限与配额后调用。只从新近的三个候选话题中选，跳过两天内已经搜过的。
    pub fn plan_search(
        &self,
        now: f64,
        choice_roll: f64,
        x_roll: f64,
    ) -> Result<Option<SearchPlan>> {
        if !self.can_scout()? {
            return Ok(None);
        }
        let topics = self.store.interests(self.channel)?;
        let candidates: Vec<_> = topics
            .iter()
            .filter(|(_, k, used, _)| k != "blocked" && *used < now - 2. * 86400.)
            .take(3)
            .collect();
        let Some((raw, _, _, _)) = candidates.get(index(choice_roll, candidates.len())) else {
            return Ok(None);
        };
        let topic = clean_topic(raw);
        if topic.is_empty()
            || topics
                .iter()
                .any(|(t, k, _, _)| k == "blocked" && folded(t) == folded(&topic))
        {
            return Ok(None);
        }
        let since = self
            .local(now)?
            .date_naive()
            .checked_sub_days(Days::new(self.cfg.engine.bubble_fresh_days as u64))
            .ok_or(Error::InvalidQuery)?;
        let mut queries = Vec::new();
        if percentile(x_roll) < self.cfg.engine.bubble_x_share {
            queries.push(format!("{topic} site:x.com after:{since}"));
        }
        queries.push(format!("{topic} after:{since}"));
        self.store
            .use_interest(self.channel, &topic, now, self.cfg.engine.bubble_max_topics)?;
        Ok(Some(SearchPlan { topic, queries }))
    }
}
