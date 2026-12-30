//! 对话引擎的数据类型。附件只保留下载入口，接收消息时不主动下载。
//! 含私信、文件正文、图片或模型推理内容的结构不自动派生 Debug。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{error::Error, future::Future, pin::Pin, sync::Arc};

/// 发给模型的角色。历史记录的来源、审核状态等内部字段不进入请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    /// 纯文本或按原顺序排列的文本和图片块。保留原始 assistant JSON 字符串。
    pub content: Value,
}

impl ChatMessage {
    pub fn new(role: Role, content: impl Into<Value>) -> Self {
        Self {
            role,
            content: content.into(),
        }
    }
}

type FetchResult = Result<Vec<u8>, Box<dyn Error + Send + Sync>>;
pub type AttachmentFetch =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = FetchResult> + Send>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct FileAttachment {
    /// 原始 Discord 附件编号。相同文件名和大小也可能是不同的上传。
    pub id: Option<u64>,
    pub filename: String,
    pub content_type: Option<String>,
    /// 0 代表大小未知。
    pub size: u64,
    pub fetch: Option<AttachmentFetch>,
}

// 同一个附件重新生成下载回调时不算内容变化。
impl PartialEq for FileAttachment {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.filename == other.filename
            && self.content_type == other.content_type
            && self.size == other.size
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    #[default]
    Image,
    Gif,
    Preview,
    Sticker,
}

#[derive(Clone, Default, PartialEq)]
pub struct ImageAttachment {
    pub file: FileAttachment,
    pub kind: ImageKind,
}

/// 兼容 Python 的 bool(value)，用于读取动态 JSON 字段。
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct FileText {
    pub kind: String,
    pub text: String,
    pub detail: String,
    pub error: String,
    pub images: Vec<String>,
    pub transient: bool,
    pub truncated: bool,
}

impl FileText {
    /// 只收下解析子进程返回的内嵌图片，外部 URL 不能作为文件里的图片传给模型。
    pub fn from_dict(data: &Value) -> Self {
        if !data.is_object() {
            return Self {
                error: "解析失败".into(),
                ..Self::default()
            };
        }
        let field = |name: &str| match &data[name] {
            Value::String(text) => text.clone(),
            Value::Bool(true) => "True".to_owned(),
            value if truthy(value) => value.to_string(),
            _ => String::new(),
        };
        let images = data["images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| s.starts_with("data:image/"))
            .map(str::to_owned)
            .collect();
        Self {
            kind: field("kind"),
            text: field("text"),
            detail: field("detail"),
            error: field("error"),
            images,
            transient: truthy(&data["transient"]),
            truncated: truthy(&data["truncated"]),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocSource {
    #[default]
    #[serde(rename = "文件")]
    File,
    #[serde(rename = "链接")]
    Link,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct DocBlock {
    pub label: String,
    pub filename: String,
    pub result: FileText,
    pub source: DocSource,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkRef {
    pub url: String,
    pub title: Option<String>,
    pub site: Option<String>,
    pub preview_image: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkResult {
    pub title: String,
    pub result: FileText,
    /// 实际产生费用的 Fetch 次数。
    pub paid: u64,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Picture {
    pub data: Vec<u8>,
    pub mime: String,
    pub uri: String,
    pub description: String,
    pub host: String,
}

impl Picture {
    pub fn filename(&self) -> &'static str {
        match self.mime.as_str() {
            "image/jpeg" => "image.jpg",
            "image/gif" => "image.gif",
            "image/webp" => "image.webp",
            _ => "image.png",
        }
    }
}

/// 服务器自己的表情。正文里只写 :名字:，长什么样另外看图，看过以后记下一句说明。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomEmoji {
    /// 换了图就是另一个 ID。普通表情没有 ID，是 0。
    pub id: u64,
    pub name: String,
    /// 空的是还没看过图，或者没看成。
    pub note: String,
}

#[derive(Clone, Default, PartialEq)]
pub struct IncomingMessage {
    /// 作者直接写下的原文，保留原始提及，不包括转发、附件或自动展开的预览。
    pub authored_text: Option<String>,
    /// Discord 原始附件编号，只在编辑时比对。没有编号的适配器回退到文件信息。
    pub attachment_ids: Option<Vec<u64>>,
    /// 换服前收到、仍待回复的私信可继续参与私聊，其原话不能转到新服务器的近期摘录。
    pub moved_dm: bool,
    pub message_id: u64,
    pub channel_id: u64,
    /// 私信使用绑定的服务器 ID。连通组 ID 属于历史记录，不能填在这里。
    pub guild_id: u64,
    pub author_id: u64,
    pub author_name: String,
    pub text: String,
    pub is_bot: bool,
    pub parent_id: Option<u64>,
    pub category_id: Option<u64>,
    pub reply_to_id: Option<u64>,
    pub reply_to_bot: bool,
    pub mentions_bot: bool,
    pub images: Vec<ImageAttachment>,
    pub files: Vec<FileAttachment>,
    pub stickers: Vec<String>,
    /// 正文里用到的服务器表情，同名的只有第一个。
    pub emojis: Vec<CustomEmoji>,
    pub links: Vec<LinkRef>,
    /// 适配器已经从原文提取过网址，不能再从嵌入的预览描述中二次提取。
    pub links_parsed: bool,
    pub received_at: f64,
    pub trigger: bool,
    /// 没 @ 它、接着聊的时候让它办事，已经按叫了它办过。只算一次。
    pub asked: bool,
    pub awaiting_embeds: bool,
    pub from_owner: bool,
    pub mentioned: Vec<(u64, String)>,
    pub private: bool,
}

impl IncomingMessage {
    pub fn addressed(&self) -> bool {
        !self.is_bot && (self.mentions_bot || self.reply_to_bot)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub hit: u64,
    pub miss: u64,
    pub output: u64,
    pub reasoning: u64,
    pub estimated: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Completion {
    pub content: String,
    pub reasoning: Option<String>,
    pub usage: Usage,
    pub finish_reason: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChannelInfo {
    pub guild_name: String,
    pub channel_name: String,
    pub bot_name: String,
    pub emojis: Vec<String>,
    /// 和 emojis 一一对应，查说明用。
    #[serde(skip)]
    pub emoji_ids: Vec<u64>,
    pub stickers: Vec<String>,
    pub dm_with: Option<String>,
    pub dm_user: Option<u64>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChannelPlace {
    pub guild_id: u64,
    pub name: String,
    pub parent_id: Option<u64>,
    pub category_id: Option<u64>,
    /// 只有确认所有人可见时才置为 true。
    pub public: bool,
    pub private_thread: bool,
    pub dm: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    pub summary: String,
    pub sources: Vec<(String, String)>,
    pub usage: Usage,
    pub provider: String,
    /// 实际产生费用的 Search 次数。
    pub paid: u64,
}
