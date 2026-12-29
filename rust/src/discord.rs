//! Discord 网关和 REST 适配器。测试入口固定白名单，生产入口按实际入服范围工作。
pub mod admin;
pub mod announce;
pub mod commands;
pub mod delivery;
pub mod gateway;
pub mod incoming;
mod mentions;
mod naming;
pub mod owner;
mod pages;
pub mod rest;
mod runtime;
mod scope;
mod songs;
mod state;
pub mod ui;
pub use runtime::{Bot, now, sync_commands};
pub use scope::{Restrictions, production};

use serde_json::Value;

/// Discord 在 JSON 中用十进制字符串表示雪花 ID。内部只接受 SQLite 可表示的正值。
pub fn id(value: &Value) -> Option<u64> {
    value
        .as_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .or_else(|| value.as_u64())
        .filter(|n| *n > 0 && *n <= i64::MAX as u64)
}
