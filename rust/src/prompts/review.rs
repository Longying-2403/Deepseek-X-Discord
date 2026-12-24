use super::{format_prompt, templates::*};
use serde::Deserialize;

/// 回顾历史时只提供已启用的动作及其 JSON 示例。
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewPrompt {
    pub name: String,
    pub cards: bool,
    pub memory: bool,
    pub card_max: usize,
    pub entry_max: usize,
    pub count: usize,
    pub max_entries: usize,
    pub dm: bool,
    pub dm_memory: bool,
    pub dm_count: usize,
    pub dm_max_entries: usize,
    pub dm_entry_max: usize,
    pub group: Option<String>,
    pub foreign: usize,
    pub shared: Option<String>,
}

impl Default for ReviewPrompt {
    fn default() -> Self {
        Self {
            name: String::new(),
            cards: false,
            memory: false,
            card_max: 1600,
            entry_max: 200,
            count: 0,
            max_entries: 50,
            dm: false,
            dm_memory: false,
            dm_count: 0,
            dm_max_entries: 150,
            dm_entry_max: 200,
            group: None,
            foreign: 0,
            shared: None,
        }
    }
}

pub fn build_review_prompt(ctx: &ReviewPrompt) -> String {
    let mut what = Vec::new();
    let mut parts = String::from(if ctx.dm { REVIEW_DM } else { "" });
    let mut schema = Vec::new();
    if ctx.cards {
        what.push("说过话的人现在的人设卡");
        let rule = if ctx.dm {
            REVIEW_CARDS_SENSITIVE_DM
        } else {
            REVIEW_CARDS_SENSITIVE
        };
        parts.push_str(&format_prompt(
            REVIEW_CARDS,
            &[("card_max", &ctx.card_max.to_string()), ("sensitive", rule)],
        ));
        schema.push((
            "cards",
            r#"[{"to": 他自己那条消息的编号, "name": "他的名字", "text": "改好之后完整的人设卡"}]"#,
        ));
    }
    if ctx.memory {
        what.push(if ctx.group.is_some() {
            "组里现在共用的长期记忆"
        } else {
            "这个服务器现在的长期记忆"
        });
        let template = if ctx.foreign > 0 && ctx.count > ctx.max_entries {
            REVIEW_MEMORY_OVER
        } else if ctx.foreign > 0 && ctx.count == ctx.max_entries {
            REVIEW_MEMORY_FULL
        } else {
            REVIEW_MEMORY_ROOM
        };
        let fullness = format_prompt(
            template,
            &[
                ("count", &ctx.count.to_string()),
                ("max_entries", &ctx.max_entries.to_string()),
            ],
        );
        parts.push_str(&format_prompt(
            REVIEW_MEMORY,
            &[
                ("entry_max", &ctx.entry_max.to_string()),
                ("fullness", &fullness),
            ],
        ));
        if ctx.foreign > 0 {
            parts.push_str(&format_prompt(
                REVIEW_MEMORY_FOREIGN,
                &[("n", &ctx.foreign.to_string())],
            ));
        }
        schema.push((
            "memory",
            r#"[{"add": "新的一条"}, {"edit": 编号, "text": "改好的内容"}, {"delete": 编号}]"#,
        ));
    }
    if let Some(group) = &ctx.group
        && (ctx.cards || ctx.memory)
    {
        let template = if ctx.shared.is_some() {
            REVIEW_GROUP_SHARED
        } else {
            REVIEW_GROUP
        };
        parts.push_str(&format_prompt(template, &[("guild", group)]));
    } else if let Some(shared) = &ctx.shared
        && ctx.cards
    {
        parts.push_str(&format_prompt(REVIEW_SHARED, &[("guild", shared)]));
    }
    if ctx.dm_memory {
        what.push("他的私信记忆");
        let target = if ctx.cards {
            REVIEW_DM_WHERE_CARDS
        } else {
            REVIEW_DM_WHERE_NO_CARDS
        };
        parts.push_str(&format_prompt(
            REVIEW_DM_MEMORY,
            &[
                ("entry_max", &ctx.dm_entry_max.to_string()),
                ("count", &ctx.dm_count.to_string()),
                ("max_entries", &ctx.dm_max_entries.to_string()),
                ("where", target),
            ],
        ));
        schema.push(("dm_memory", r#"[{"add": "新的一条", "sensitive": true 或 false}, {"edit": 编号, "text": "改好的内容", "sensitive": true 或 false}, {"delete": 编号}]"#));
    }
    let object = |empty: bool| {
        let fields = schema
            .iter()
            .map(|(key, example)| {
                let example = if empty { "[]" } else { example };
                format!(r#""{key}": {example}"#)
            })
            .collect::<Vec<_>>();
        format!("{{{}}}", fields.join(", "))
    };
    let what = if what.is_empty() {
        String::new()
    } else {
        format!("，还有{}", what.join("和"))
    };
    format_prompt(
        REVIEW_SYSTEM,
        &[
            ("name", &ctx.name),
            ("what", &what),
            ("parts", &parts),
            ("schema", &object(false)),
            ("empty", &object(true)),
        ],
    )
}
