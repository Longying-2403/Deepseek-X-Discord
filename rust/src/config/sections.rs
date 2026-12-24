//! TOML 的静态部分。字段和默认值一起声明，避免缺项时另维护一份参数列表。

use serde::{Deserialize, Serialize};

macro_rules! section {
    ($name:ident { $($field:ident: $ty:ty = $default:expr,)* }) => {
        #[derive(Clone, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name { $(pub $field: $ty,)* }

        impl Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)* }
            }
        }
    };
}

section! { BotConfig {
    timezone: String = "Asia/Taipei".into(),
    database: String = "data/dsbot.sqlite3".into(),
    sync_commands_on_start: bool = true,
    log_level: String = "INFO".into(),
    tick_seconds: f64 = 5.0,
    meme_dir: String = "data/表情包".into(),
    server_meme_dir: String = "data/服务器表情包".into(),
    cards_database: String = "data/cards.sqlite3".into(),
    memory_database: String = "data/memory.sqlite3".into(),
    shared_cards: bool = false,
    music: bool = true,
    desktop_port: u16 = 8765,
} }

section! { DeepSeekConfig {
    base_url: String = "https://api.deepseek.com".into(),
    model: String = "deepseek-flash".into(),
    timeout_seconds: f64 = 90.0,
    max_retries: usize = 2,
} }

section! { EngineConfig {
    max_batch_messages: usize = 40,
    max_pending_messages: usize = 120,
    pending_max_age_seconds: f64 = 21600.0,
    max_chars_per_message: usize = 1800,
    max_images_per_round: usize = 4,
    image_max_side: usize = 1024,
    low_detail_max_side: usize = 512,
    file_max_bytes: usize = 20000000,
    file_max_chars: usize = 20000,
    file_round_max_chars: usize = 40000,
    max_files_per_round: usize = 3,
    file_timeout_seconds: f64 = 30.0,
    turn_merge_seconds: f64 = 20.0,
    bubble_from_hour: usize = 8,
    bubble_until_hour: usize = 23,
    bubble_greet_share: f64 = 0.3,
    reach_search_share: f64 = 0.3,
    reach_max_unanswered: usize = 3,
    bubble_x_share: f64 = 0.7,
    bubble_fresh_days: usize = 3,
    bubble_max_topics: usize = 20,
    typing_chars_per_second: f64 = 3.0,
    typing_min_seconds: f64 = 2.0,
    typing_max_seconds: f64 = 10.0,
    max_output_tokens: usize = 2000,
    max_thinking_tokens: usize = 6000,
    hard_stop_multiplier: f64 = 2.0,
    summary_max_chars: usize = 600,
    max_searches_per_round: usize = 2,
    search_max_chars: usize = 2000,
    share_recent_hours: f64 = 6.0,
    recall_max_chars: usize = 3000,
    share_list_limit: usize = 30,
    emoji_list_limit: usize = 100,
    sticker_list_limit: usize = 30,
    link_max_chars: usize = 4000,
    max_links_per_round: usize = 3,
    daily_link_limit: usize = 100,
    image_cooldown_seconds: f64 = 600.0,
    image_candidates: usize = 4,
    image_max_bytes: usize = 8000000,
    meme_list_limit: usize = 80,
    card_max_chars: usize = 1600,
    cards_per_round: usize = 6,
    card_list_limit: usize = 100,
    memory_max_entries: usize = 300,
    memory_entry_chars: usize = 200,
    memory_prompt_chars: usize = 10000,
    dm_memory_max_entries: usize = 150,
    dm_memory_entry_chars: usize = 200,
    dm_memory_prompt_chars: usize = 6000,
    dm_shared_prompt_chars: usize = 2000,
    remind_max_per_person: usize = 15,
    remind_max_per_server: usize = 30,
    remind_max_targets: usize = 10,
    remind_late_hours: f64 = 6.0,
    dm_memory_attach_entries: usize = 20,
    review_idle_seconds: f64 = 600.0,
    review_min_rounds: usize = 3,
    review_max_chars: usize = 16000,
} }
