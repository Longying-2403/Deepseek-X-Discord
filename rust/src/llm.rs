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
    /// 不填就用对方的默认值。0 是每次都答得差不多。
    pub temperature: Option<f64>,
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
            ..Default::default()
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
    temperature: Option<f64>,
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
        temperature: options.temperature,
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
        estimated: true,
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

fn token_count(v: &Value) -> Result<Option<u64>, ResponseError> {
    let n = match v {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(None),
        Value::String(s) => crate::textutil::normalize_number(s).and_then(|n| n.parse().ok()),
        Value::Number(n) if n.is_f64() => n
            .as_f64()
            .filter(|n| *n >= 0.0 && *n < u64::MAX as f64)
            .map(|n| n as u64),
        _ => v.as_u64(),
    };
    n.map(Some).ok_or(ResponseError::Usage)
}

fn detail(group: &Value, name: &str) -> Result<Option<u64>, ResponseError> {
    if truthy(group) && !group.is_object() {
        return Err(ResponseError::Usage);
    }
    token_count(&group[name])
}

pub fn parse_usage(usage: &Value) -> Result<Usage, ResponseError> {
    resolve_usage(usage, Usage::default)
}

// 先用回执内的总数和分项互补，实在缺值才估算，明确给出的零不能被覆盖。
fn resolve_usage(raw: &Value, estimate: impl FnOnce() -> Usage) -> Result<Usage, ResponseError> {
    if !raw.is_object() {
        return Err(ResponseError::Usage);
    }
    let hit = match token_count(&raw["prompt_cache_hit_tokens"])? {
        Some(n) => Some(n),
        None => detail(&raw["prompt_tokens_details"], "cached_tokens")?,
    };
    let miss = token_count(&raw["prompt_cache_miss_tokens"])?;
    let reasoning =
        detail(&raw["completion_tokens_details"], "reasoning_tokens")?.unwrap_or_default();
    let total = token_count(&raw["total_tokens"]).ok().flatten();
    let output = token_count(&raw["completion_tokens"])?;
    let input = token_count(&raw["prompt_tokens"])?
        .or_else(|| hit.zip(miss).map(|(h, m)| h.saturating_add(m)))
        .or_else(|| total.zip(output).and_then(|(t, o)| t.checked_sub(o)));
    let output = output.or_else(|| total.zip(input).and_then(|(t, i)| t.checked_sub(i)));
    let estimated = (input.is_none() || output.is_none()) && total != Some(0);
    let guess = if estimated {
        estimate()
    } else {
        Usage::default()
    };
    let prompt_tokens = input.unwrap_or_else(|| {
        let known = hit.or(miss).unwrap_or_default();
        guess
            .prompt_tokens
            .min(total.unwrap_or(u64::MAX).saturating_sub(reasoning))
            .max(known)
    });
    let hit = hit.unwrap_or_else(|| match miss {
        Some(miss) => prompt_tokens.saturating_sub(miss),
        None if input.is_none() => guess.hit.min(prompt_tokens),
        None => 0,
    });
    Ok(Usage {
        prompt_tokens,
        hit,
        miss: miss.unwrap_or_else(|| prompt_tokens.saturating_sub(hit)),
        output: output
            .or_else(|| total.and_then(|t| t.checked_sub(prompt_tokens)))
            .unwrap_or_else(|| guess.output.max(reasoning)),
        reasoning,
        estimated,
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
        Usage {
            estimated: true,
            ..Default::default()
        }
    };
    Ok(Completion {
        content,
        reasoning: message["reasoning_content"].as_str().map(str::to_owned),
        usage,
        finish_reason: choice["finish_reason"].as_str().map(str::to_owned),
    })
}

/// 兼容接口可能只报告输入或输出。只补缺失的部分，接口明确给出的 0 仍是实测值。
pub fn billed_usage(data: &Value, messages: &[ChatMessage], max_tokens: Option<usize>) -> Usage {
    let estimate = || estimate_usage(messages, max_tokens);
    resolve_usage(&data["usage"], estimate).unwrap_or_else(|_| estimate())
}
