//! DeepSeek 的请求、响应与 HTTP 客户端。账本交给调用方统一结算。

mod client;
pub use client::DeepSeekClient;

use crate::{
    config::EngineConfig,
    models::{ChatMessage, Completion, Role, Usage, truthy},
    render::content_tokens,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_MAX_TOKENS: usize = 4096;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Thinking {
    #[default]
    Off,
    Low,
    High,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct RequestOptions {
    pub thinking: Thinking,
    pub json_mode: bool,
    pub max_tokens: Option<usize>,
    pub user_id: Option<String>,
}

impl RequestOptions {
    /// 群聊与私信都使用所属服务器的缓存标识。思考模式的上限包含推理用量。
    pub fn for_chat(guild_id: u64, thinking: Thinking, engine: &EngineConfig) -> Self {
        Self {
            thinking,
            json_mode: true,
            max_tokens: Some(match thinking {
                Thinking::Off => engine.max_output_tokens,
                Thinking::Low | Thinking::High => engine.max_thinking_tokens,
            }),
            user_id: Some(format!("guild-{guild_id}")),
        }
    }
}

#[derive(Serialize)]
struct Mode {
    #[serde(rename = "type")]
    kind: &'static str,
}

/// 借用已构造的消息序列，序列化请求时不再复制整份图片和历史。
#[derive(Serialize)]
pub struct Payload<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    thinking: Mode,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<&'a str>,
}

/// 已存储的轮次直接追加。当前时间和本轮动态提示只出现在末尾的 user 消息里。
pub fn build_messages(
    system: impl Into<String>,
    history: impl IntoIterator<Item = ChatMessage>,
    content: Value,
) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::new(Role::System, system.into())];
    messages.extend(history);
    messages.push(ChatMessage::new(Role::User, content));
    messages
}

pub fn build_payload<'a>(
    model: &'a str,
    messages: &'a [ChatMessage],
    options: &'a RequestOptions,
) -> Payload<'a> {
    let enabled = options.thinking != Thinking::Off;
    Payload {
        model,
        messages,
        thinking: Mode {
            kind: if enabled { "enabled" } else { "disabled" },
        },
        reasoning_effort: enabled.then_some(options.thinking),
        response_format: options.json_mode.then_some(Mode {
            kind: "json_object",
        }),
        max_tokens: options.max_tokens.filter(|&n| n != 0),
        user_id: options.user_id.as_deref().filter(|s| !s.is_empty()),
    }
}

/// 超时或响应中断时，最后两条消息算未命中，前缀算命中，输出按上限的一半估算。
pub fn estimate_usage(messages: &[ChatMessage], max_tokens: Option<usize>) -> Usage {
    let (prefix, tail) = messages.split_at(messages.len().saturating_sub(2));
    let count = |slice: &[ChatMessage]| {
        slice
            .iter()
            .map(|msg| content_tokens(&msg.content))
            .sum::<u64>()
    };
    let hit = count(prefix);
    let miss = count(tail);
    let max = max_tokens.filter(|&n| n != 0).unwrap_or(DEFAULT_MAX_TOKENS);
    Usage {
        prompt_tokens: hit + miss,
        hit,
        miss,
        output: (max / 2) as u64,
        reasoning: 0,
    }
}

/// 不把可能含私信或推理文本的原始响应放进错误信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseError {
    Choices,
    Message,
    Usage,
}

impl std::fmt::Display for ResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Choices => "模型响应缺少有效的 choices",
            Self::Message => "模型响应的消息格式不对",
            Self::Usage => "模型响应的用量格式不对",
        })
    }
}

impl std::error::Error for ResponseError {}

fn token_count(v: &Value) -> Result<u64, ResponseError> {
    if !truthy(v) {
        return Ok(0);
    }
    match v {
        Value::String(s) => crate::textutil::normalize_number(s)
            .and_then(|n| n.parse().ok())
            .ok_or(ResponseError::Usage),
        Value::Number(n) if n.is_f64() => n
            .as_f64()
            .filter(|n| *n >= 0.0 && *n < u64::MAX as f64)
            .map(|n| n as u64)
            .ok_or(ResponseError::Usage),
        _ => v.as_u64().ok_or(ResponseError::Usage),
    }
}

fn detail(group: &Value, name: &str) -> Result<u64, ResponseError> {
    if truthy(group) && !group.is_object() {
        return Err(ResponseError::Usage);
    }
    token_count(&group[name])
}

pub fn parse_usage(usage: &Value) -> Result<Usage, ResponseError> {
    if !usage.is_object() {
        return Err(ResponseError::Usage);
    }
    let prompt_tokens = token_count(&usage["prompt_tokens"])?;
    let hit = match &usage["prompt_cache_hit_tokens"] {
        Value::Null => detail(&usage["prompt_tokens_details"], "cached_tokens")?,
        n => token_count(n)?,
    };
    let miss = match &usage["prompt_cache_miss_tokens"] {
        Value::Null => prompt_tokens.saturating_sub(hit),
        n => token_count(n)?,
    };
    Ok(Usage {
        prompt_tokens,
        hit,
        miss,
        output: token_count(&usage["completion_tokens"])?,
        reasoning: detail(&usage["completion_tokens_details"], "reasoning_tokens")?,
    })
}

pub fn parse_completion(data: &Value) -> Result<Completion, ResponseError> {
    let choice = data["choices"]
        .get(0)
        .filter(|c| c.is_object())
        .ok_or(ResponseError::Choices)?;
    let message = &choice["message"];
    if truthy(message) && !message.is_object() {
        return Err(ResponseError::Message);
    }
    let content = &message["content"];
    let content = if truthy(content) {
        content.as_str().ok_or(ResponseError::Message)?.to_owned()
    } else {
        String::new()
    };
    let usage = if truthy(&data["usage"]) {
        parse_usage(&data["usage"])?
    } else {
        Usage::default()
    };
    Ok(Completion {
        content,
        reasoning: message["reasoning_content"].as_str().map(str::to_owned),
        usage,
        finish_reason: choice["finish_reason"].as_str().map(str::to_owned),
    })
}

/// HTTP 成功但响应正文不可用时，优先采用返回的用量，确实没有才估算。
pub fn billed_usage(data: &Value, messages: &[ChatMessage], max_tokens: Option<usize>) -> Usage {
    parse_usage(&data["usage"]).unwrap_or_else(|_| estimate_usage(messages, max_tokens))
}
