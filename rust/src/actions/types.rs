use crate::memory::MemoryOp;
use serde::Serialize;

/// quote 仅在 to 有效且模型明确要求引用时才生效。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub to: Option<i32>,
    pub quote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Server,
    Channel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopOp {
    Open,
    Close,
    Url,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicOp {
    Play(String),
    Skip,
    Pause,
    Resume,
    Stop,
    Queue,
    Remove(Removal),
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Removal {
    Latest,
    Index(i32),
    Query(String),
}

#[derive(Clone, PartialEq)]
pub enum ReminderOp {
    Add {
        text: String,
        at: Option<String>,
        minutes: Option<f64>,
        who: Vec<String>,
        dm: bool,
        say: Option<String>,
    },
    Cancel(Option<String>),
    List(Option<String>),
}

/// 动作只描述模型的意图。是否有权执行仍由调用方检查。
#[derive(Clone, PartialEq)]
pub enum Action {
    Reply {
        target: Target,
        messages: Vec<String>,
    },
    React {
        to: Option<i32>,
        emoji: String,
    },
    Sticker {
        target: Target,
        name: String,
    },
    Meme {
        target: Target,
        name: String,
    },
    Pick {
        target: Target,
        image: i32,
    },
    Read {
        to: i32,
    },
    Search {
        query: String,
    },
    Image {
        query: String,
    },
    Recall {
        channel: String,
        about: Option<String>,
    },
    Persona {
        to: Option<i32>,
        text: Option<String>,
        scope: Option<Scope>,
        undo: bool,
    },
    Card {
        to: i32,
        text: String,
    },
    Memory(MemoryOp),
    DmMemory(MemoryOp),
    Who {
        name: String,
    },
    Music {
        to: Option<i32>,
        op: MusicOp,
    },
    Desktop {
        to: Option<i32>,
        op: DesktopOp,
        target: String,
    },
    Remind {
        to: Option<i32>,
        op: ReminderOp,
    },
}

// 调试输出也可能进入日志，只显示动作名，避免输出私信、卡片和提醒正文。
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(self.kind()).finish_non_exhaustive()
    }
}

impl Action {
    /// 模型写进去的话，用来核对有没有用到刚撤回的内容。
    pub fn texts(&self) -> Vec<&str> {
        match self {
            Self::Reply { messages, .. } => messages.iter().map(String::as_str).collect(),
            Self::Search { query } | Self::Image { query } => vec![query],
            Self::Card { text, .. } => vec![text],
            Self::Desktop { target, .. } => vec![target],
            Self::Recall { about: text, .. } | Self::Persona { text, .. } => {
                text.as_deref().into_iter().collect()
            }
            Self::Memory(op) | Self::DmMemory(op) => match op {
                MemoryOp::Add { text, .. } => vec![text],
                MemoryOp::Edit { text, .. } => text.as_deref().into_iter().collect(),
                MemoryOp::Delete(_) => Vec::new(),
            },
            Self::Music { op, .. } => match op {
                MusicOp::Play(query) | MusicOp::Remove(Removal::Query(query)) => vec![query],
                _ => Vec::new(),
            },
            Self::Remind { op, .. } => match op {
                ReminderOp::Add { text, say, .. } => std::iter::once(text.as_str())
                    .chain(say.as_deref())
                    .collect(),
                ReminderOp::Cancel(text) | ReminderOp::List(text) => {
                    text.as_deref().into_iter().collect()
                }
            },
            Self::React { .. }
            | Self::Sticker { .. }
            | Self::Meme { .. }
            | Self::Pick { .. }
            | Self::Read { .. }
            | Self::Who { .. } => Vec::new(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Reply { .. } => "reply",
            Self::React { .. } => "react",
            Self::Sticker { .. } => "sticker",
            Self::Meme { .. } => "meme",
            Self::Pick { .. } => "pick",
            Self::Read { .. } => "read",
            Self::Search { .. } => "search",
            Self::Image { .. } => "image",
            Self::Recall { .. } => "recall",
            Self::Persona { .. } => "persona",
            Self::Card { .. } => "card",
            Self::Memory(_) => "memory",
            Self::DmMemory(_) => "dm_memory",
            Self::Who { .. } => "who",
            Self::Music { .. } => "music",
            Self::Desktop { .. } => "desktop",
            Self::Remind { .. } => "remind",
        }
    }
}
