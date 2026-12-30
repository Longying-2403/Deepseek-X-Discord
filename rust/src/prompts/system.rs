use super::{clean_persona, format_prompt, templates::*};
use crate::textutil::is_space;
use serde::Deserialize;
use std::collections::HashMap;

/// 构造一次请求所需的上下文。列表为 None 表示功能关闭，空列表表示已开启但还没有记录。
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SystemPrompt {
    pub guild: String,
    pub channel: String,
    pub name: String,
    pub persona: String,
    pub summary: Option<String>,
    pub search: bool,
    pub auto_search: bool,
    pub share: bool,
    pub emojis: Vec<String>,
    /// 看过图的那些长什么样，按名字查。
    pub emoji_notes: HashMap<String, String>,
    pub stickers: Vec<String>,
    pub more_emojis: usize,
    pub more_stickers: usize,
    pub memes: Vec<String>,
    pub more_memes: usize,
    pub images: bool,
    pub links: String,
    pub auto_links: bool,
    pub cards: Option<Vec<String>>,
    pub more_cards: usize,
    pub cards_elsewhere: usize,
    pub cards_shared: bool,
    pub memories: Option<Vec<(usize, String)>>,
    pub memory_max: usize,
    pub card_max: usize,
    pub entry_max: usize,
    pub music: bool,
    pub remind: bool,
    pub dm_with: Option<String>,
    pub dm_prompt: String,
    pub desktop: Option<Vec<String>>,
    pub dm_memories: Option<Vec<(usize, String, bool)>>,
    pub dm_memory_max: usize,
    pub dm_entry_max: usize,
    pub dm_memory_more: usize,
    pub group: Option<Vec<String>>,
    pub memory_foreign: usize,
    pub memory_more: usize,
    pub shared_notes: Vec<(String, String)>,
    pub sync: Option<Vec<String>>,
    pub sync_here: Option<String>,
    pub sync_past: Option<String>,
    pub sync_foreign: bool,
    pub sync_cards: bool,
}

impl Default for SystemPrompt {
    fn default() -> Self {
        Self {
            guild: String::new(),
            channel: String::new(),
            name: String::new(),
            persona: String::new(),
            summary: None,
            search: false,
            auto_search: false,
            share: false,
            emojis: vec![],
            emoji_notes: HashMap::new(),
            stickers: vec![],
            more_emojis: 0,
            more_stickers: 0,
            memes: vec![],
            more_memes: 0,
            images: false,
            links: "off".into(),
            auto_links: false,
            cards: None,
            more_cards: 0,
            cards_elsewhere: 0,
            cards_shared: false,
            memories: None,
            memory_max: 50,
            card_max: 1600,
            entry_max: 200,
            music: false,
            remind: true,
            dm_with: None,
            dm_prompt: String::new(),
            desktop: None,
            dm_memories: None,
            dm_memory_max: 150,
            dm_entry_max: 200,
            dm_memory_more: 0,
            group: None,
            memory_foreign: 0,
            memory_more: 0,
            shared_notes: vec![],
            sync: None,
            sync_here: None,
            sync_past: None,
            sync_foreign: false,
            sync_cards: true,
        }
    }
}

fn listing(text: String, more: usize) -> String {
    match (text.is_empty(), more) {
        (true, 0) => "没有".into(),
        (true, _) => format!("有 {more} 个，没列出来"),
        (false, 0) => text,
        (false, _) => format!("{text}（还有 {more} 个没列出来）"),
    }
}

fn fallback<'a>(text: &'a str, otherwise: &'a str) -> &'a str {
    if text.is_empty() { otherwise } else { text }
}

/// 与 Python splitlines() 一致。每一行偏好都加引用标记，包含中间空行。
fn preferences(text: &str) -> String {
    text.replace("\r\n", "\n")
        .split_terminator([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl SystemPrompt {
    fn shared_cards(&self) -> bool {
        self.cards_shared && self.cards.is_some()
    }

    fn group_members(&self) -> Option<&[String]> {
        self.group.as_deref().filter(|members| !members.is_empty())
    }

    fn append_identity(&self, text: &mut String) {
        let persona = clean_persona(&self.persona);
        let persona = fallback(&persona, DEFAULT_PERSONA);
        if let Some(user) = &self.dm_with {
            let (whose, reach) = if self.shared_cards() {
                (IDENTITY_DM_WHOSE_SHARED, IDENTITY_DM_CARD_REACH_SHARED)
            } else {
                (IDENTITY_DM_WHOSE, "")
            };
            text.push_str(&format_prompt(
                IDENTITY_DM,
                &[
                    ("user", user),
                    ("guild", &self.guild),
                    ("name", &self.name),
                    ("persona", persona),
                    ("whose", whose),
                    ("card_reach", reach),
                ],
            ));
            if !self.dm_prompt.is_empty() {
                text.push_str(&format_prompt(
                    DM_PROMPT_BLOCK,
                    &[("preferences", &preferences(&self.dm_prompt))],
                ));
            }
        } else {
            text.push_str(&format_prompt(
                IDENTITY,
                &[
                    ("guild", &self.guild),
                    ("channel", &self.channel),
                    ("name", &self.name),
                    ("persona", persona),
                ],
            ));
        }
    }

    fn cards_line(&self) -> String {
        let Some(cards) = &self.cards else {
            return "这里没开".into();
        };
        let shared = if self.shared_cards() {
            "所有服务器共用，每人一张，"
        } else {
            ""
        };
        let mut line = format!("能用（{shared}每张最多 {} 字）", self.card_max);
        if cards.is_empty() && self.more_cards == 0 {
            line.push_str(if self.cards_elsewhere > 0 {
                "，这里还没有人有卡"
            } else {
                "，现在还没有人有卡"
            });
        } else {
            line.push_str("，有卡的人：");
            line.push_str(&listing(cards.join("、"), self.more_cards));
        }
        // 不显示别的服务器的具体人数，让这里的缓存不受那里人数变化的影响。
        if self.cards_elsewhere > 0 {
            line.push_str("；另外还有人有卡，没在这里的频道出现过（聊到时也能按名字查）");
        }
        line
    }

    fn memory_line(&self) -> String {
        let Some(entries) = &self.memories else {
            return "这里没开".into();
        };
        let count = entries.len() + self.memory_more;
        let mut line = format!(
            "能用，在最后面「长期记忆」里（现在 {count} 条，最多 {} 条，每条最多 {} 字）",
            self.memory_max, self.entry_max
        );
        if self.group_members().is_some() {
            if count > self.memory_max {
                line.push_str(MEMORY_OVER);
            } else if count == self.memory_max && self.memory_foreign > 0 {
                line.push_str(MEMORY_FULL);
            }
        }
        line
    }

    fn tools(&self) -> String {
        let search = match (self.search, self.auto_search) {
            (false, _) => "这里不能用",
            (true, false) => "能用",
            (true, true) => "能用（没人叫你时也能搜）",
        };
        let mode = match self.links.as_str() {
            "all" | "x" => self.links.as_str(),
            _ => "off",
        };
        let mut links = LINKS_MODES
            .iter()
            .find(|(key, _)| *key == mode)
            .expect("链接模式缺少说明")
            .1
            .to_owned();
        if self.auto_links && mode != "off" {
            links.push_str("（没人叫你时也能打开）");
        }
        let emojis = self
            .emojis
            .iter()
            .map(|name| match self.emoji_notes.get(name) {
                Some(note) => format!(":{name}:〔{note}〕"),
                None => format!(":{name}:"),
            })
            .collect::<Vec<_>>()
            .join(" ");
        format_prompt(
            TOOLS_BLOCK,
            &[
                ("search", search),
                (
                    "channels",
                    if self.share {
                        "开了记忆共享，能翻记录的频道写在聊天记录里"
                    } else {
                        "这里没开记忆共享，看不到别的频道"
                    },
                ),
                ("emojis", &listing(emojis, self.more_emojis)),
                (
                    "stickers",
                    &listing(self.stickers.join("、"), self.more_stickers),
                ),
                ("memes", &listing(self.memes.join("、"), self.more_memes)),
                (
                    "images",
                    if self.images {
                        "能用"
                    } else {
                        "这里不能用"
                    },
                ),
                ("links", &links),
                ("cards", &self.cards_line()),
                ("memory", &self.memory_line()),
                (
                    "music",
                    if self.music {
                        "能用（只能放 B站的视频，不放直播）"
                    } else {
                        "这里不能用"
                    },
                ),
                (
                    "remind",
                    if self.remind {
                        "能用"
                    } else {
                        "这里没开"
                    },
                ),
            ],
        )
    }

    fn append_scopes(&self, text: &mut String) {
        if let Some(group) = self.group_members() {
            let others = group
                .iter()
                .map(|s| format!("「{s}」"))
                .collect::<Vec<_>>()
                .join("、");
            let shares = if self.cards_shared {
                GROUP_SHARES_NO_CARDS
            } else {
                GROUP_SHARES
            };
            text.push_str(&format_prompt(
                GROUP_BLOCK,
                &[("others", &others), ("shares", shares)],
            ));
        }
        if let Some(sync) = &self.sync {
            let default_here = format!("#{}", self.channel);
            let here = fallback(self.sync_here.as_deref().unwrap_or_default(), &default_here);
            let mut foreign = String::new();
            if self.sync_foreign {
                foreign.push_str(SYNC_FOREIGN);
                if !self.sync_cards {
                    foreign.push_str(SYNC_FOREIGN_CARDS);
                }
            }
            text.push_str(&format_prompt(
                SYNC_BLOCK,
                &[
                    ("here", here),
                    ("others", fallback(&sync.join("、"), "别的频道")),
                    ("foreign", &foreign),
                ],
            ));
        }
        if self.shared_cards() {
            text.push_str(CARDS_SHARED_BLOCK);
        }
    }

    fn append_memories(&self, text: &mut String) {
        if let Some(memories) = &self.memories {
            let mut entries = memories
                .iter()
                .map(|(no, s)| format!("({no}) {s}"))
                .collect::<Vec<_>>()
                .join("\n");
            if entries.is_empty() {
                entries.push_str("（还没有）");
            }
            if self.memory_more > 0 {
                entries.push('\n');
                entries.push_str(&format_prompt(
                    MEMORY_MORE,
                    &[("n", &self.memory_more.to_string())],
                ));
            }
            let template = if self.group_members().is_some() {
                MEMORY_BLOCK_GROUP
            } else {
                MEMORY_BLOCK
            };
            text.push_str(&format_prompt(template, &[("entries", &entries)]));
        }
        if !self.shared_notes.is_empty() {
            let notes = self
                .shared_notes
                .iter()
                .map(|(name, s)| format!("- {name}：{s}"))
                .collect::<Vec<_>>()
                .join("\n");
            text.push_str(&format_prompt(SHARED_NOTES_BLOCK, &[("entries", &notes)]));
        }
        if let (Some(user), Some(memories)) = (&self.dm_with, &self.dm_memories) {
            let lines = memories
                .iter()
                .map(|(no, s, sensitive)| {
                    let marker = if *sensitive { "〔敏感〕" } else { "" };
                    format!("({no}) {s}{marker}")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let more = if self.dm_memory_more > 0 {
                format!("比较早的 {} 条没列在这里。", self.dm_memory_more)
            } else {
                String::new()
            };
            let target = if self.cards.is_some() {
                DM_MEMORY_WHERE_CARDS
            } else {
                DM_MEMORY_WHERE_NO_CARDS
            };
            text.push_str(&format_prompt(
                DM_MEMORY_BLOCK,
                &[
                    ("user", user),
                    ("entries", fallback(&lines, "（还没有）")),
                    ("count", &(memories.len() + self.dm_memory_more).to_string()),
                    ("max_entries", &self.dm_memory_max.to_string()),
                    ("entry_max", &self.dm_entry_max.to_string()),
                    ("more", &more),
                    ("where", target),
                ],
            ));
        }
    }
}

/// 固定规则保持在最前。同一轮变化的信息由 render 写入当前消息。
pub fn build_system_prompt(ctx: &SystemPrompt) -> String {
    let mut text = String::with_capacity(SYSTEM_RULES.len() + 4096);
    text.push_str(SYSTEM_RULES);
    ctx.append_identity(&mut text);
    text.push_str(&ctx.tools());
    ctx.append_scopes(&mut text);
    ctx.append_memories(&mut text);
    if let Some(apps) = &ctx.desktop {
        text.push_str(&format_prompt(
            DESKTOP_BLOCK,
            &[(
                "apps",
                fallback(&apps.join("、"), "还没有（电脑上的小程序还没连上过）"),
            )],
        ));
    }
    if ctx.sync.is_some()
        && let Some(past) = ctx.sync_past.as_deref().filter(|s| !s.is_empty())
    {
        text.push_str(&format_prompt(
            SYNC_PAST_BLOCK,
            &[("past", past.trim_matches(is_space))],
        ));
    }
    if let Some(summary) = ctx.summary.as_deref().filter(|s| !s.is_empty()) {
        let template = if ctx.sync.is_some() {
            SUMMARY_BLOCK_SYNC
        } else {
            SUMMARY_BLOCK
        };
        text.push_str(&format_prompt(
            template,
            &[("summary", summary.trim_matches(is_space))],
        ));
    }
    text
}
