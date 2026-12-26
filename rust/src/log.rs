//! 运行日志：时间、级别、内容，写到标准错误，用 docker logs 看。
//! 聊天原文、人设卡、私信里的想法、密钥和交互令牌一律不写进来。
use crate::discord::now;
use chrono::DateTime;
use chrono_tz::Tz;
use std::{fmt, sync::OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Warning,
    Error,
}

static CONFIG: OnceLock<(Level, Tz)> = OnceLock::new();
static RELAY: OnceLock<fn(Level, String)> = OnceLock::new();

/// 点歌的辅助进程用：日志交给主程序一起写。
pub fn relay(to: fn(Level, String)) {
    let _ = RELAY.set(to);
}

/// 没调用过就不输出，测试和离线回放保持安静。时间按配置里的时区写。
pub fn init(level: &str, tz: &str) {
    let level = match level.trim().to_ascii_uppercase().as_str() {
        "WARNING" | "WARN" => Level::Warning,
        "ERROR" | "CRITICAL" => Level::Error,
        _ => Level::Info,
    };
    let _ = CONFIG.set((level, tz.parse().unwrap_or(Tz::UTC)));
}

pub fn write(level: Level, text: fmt::Arguments<'_>) {
    if let Some(relay) = RELAY.get() {
        return relay(level, text.to_string());
    }
    let Some(&(least, tz)) = CONFIG.get() else {
        return;
    };
    if level >= least {
        let name = match level {
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        };
        let when = DateTime::from_timestamp(now() as i64, 0)
            .map(|t| t.with_timezone(&tz).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        eprintln!("{when} {name} {text}");
    }
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Warning, format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($arg)*)) };
}
