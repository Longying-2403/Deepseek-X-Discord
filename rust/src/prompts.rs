//! 提示词构造。固定的文字都在 prompts/templates.rs。
//! 调用方先按本轮权限选出可用的记忆、卡片和工具，并对外来文本做标记中和。

mod review;
mod system;
#[rustfmt::skip]
mod templates;

pub use review::{ReviewPrompt, build_review_prompt};
pub use system::{SystemPrompt, build_system_prompt};
pub use templates::*;

use crate::textutil::is_space;
use regex::Regex;
use std::sync::LazyLock;

/// 只展开模板本身的命名占位符，不再扫描替换值。
/// 模板里的双花括号表示 JSON 等内容中的单个花括号。
pub fn format_prompt(template: &str, fields: &[(&str, &str)]) -> String {
    static SLOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{|\}\}|\{[a-z_]+\}").unwrap());
    let mut out = String::with_capacity(template.len());
    let mut start = 0;
    for m in SLOT.find_iter(template) {
        out.push_str(&template[start..m.start()]);
        out.push_str(match m.as_str() {
            "{{" => "{",
            "}}" => "}",
            slot => {
                let name = &slot[1..slot.len() - 1];
                fields
                    .iter()
                    .find_map(|(key, value)| (*key == name).then_some(*value))
                    .unwrap_or(slot)
            }
        });
        start = m.end();
    }
    out.push_str(&template[start..]);
    out
}

pub fn clean_persona(text: &str) -> String {
    text.replace("<人设>", "")
        .replace("</人设>", "")
        .trim_matches(is_space)
        .to_owned()
}
