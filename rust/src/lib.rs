//! DeepSeek 群友逐步迁移到 Rust 的核心逻辑。

#![forbid(unsafe_code)]

/// 和 dsbot/__init__.py 的版本号一致，测试会核对。
macro_rules! version {
    () => {
        "3.1.0"
    };
}
pub(crate) use version;
pub const VERSION: &str = version!();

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
pub mod music;
pub mod net;
pub mod pricing;
pub mod prompts;
pub mod quota;
pub mod render;
pub mod settings;
pub mod store;
pub mod textutil;
pub mod voice;
pub mod web;
