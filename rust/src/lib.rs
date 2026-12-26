//! DeepSeek 群友：像群友一样待在 Discord 服务器里的聊天 Bot。

#![forbid(unsafe_code)]

/// 版本号只写在 Cargo.toml 里。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod actions;
pub mod config;
pub mod desktop;
pub mod discord;
pub mod engine;
pub mod files;
pub mod llm;
pub mod log;
pub mod memory;
pub mod models;
mod music;
pub mod net;
pub mod pricing;
pub mod prompts;
pub mod quota;
pub mod render;
pub mod settings;
pub mod snapshot;
pub mod store;
pub mod textutil;
pub mod voice;
pub mod web;
