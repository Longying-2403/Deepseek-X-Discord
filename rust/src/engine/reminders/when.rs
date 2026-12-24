//! 按 Bot 所在时区解释提醒时间，日期不完整时取下一次。
use crate::{render::local_time, textutil::one_line};
use chrono::{DateTime, Datelike, LocalResult, NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::{GapInfo, Tz};
use regex::Regex;
use std::sync::LazyLock;

pub const MIN_AHEAD: f64 = 30.;
pub const MAX_AHEAD: f64 = 366. * 86400.;

fn timestamp(zone: Tz, local: NaiveDateTime, fold: bool) -> Option<f64> {
    if !(1..=9999).contains(&local.year()) {
        return None;
    }
    // 和 ZoneInfo 一致，夏令时跳过的钟点使用切换前的偏移，重复的钟点默认取较早的一个。
    let micros = match zone.from_local_datetime(&local) {
        LocalResult::Single(dt) => dt.timestamp_micros(),
        LocalResult::Ambiguous(a, b) => if fold { b } else { a }.timestamp_micros(),
        LocalResult::None => {
            let (_, offset) = GapInfo::new(&local, &zone)?.begin?;
            local
                .checked_sub_offset(chrono::Offset::fix(&offset))?
                .and_utc()
                .timestamp_micros()
        }
    };
    Some(micros as f64 / 1_000_000.)
}

pub fn parse_when(at: Option<&str>, minutes: Option<f64>, now: f64, tz: &str) -> Option<f64> {
    if !now.is_finite() {
        return None;
    }
    if let Some(ahead) = minutes {
        return (ahead > 0. && ahead <= MAX_AHEAD / 60. + 1.).then_some(now + ahead * 60.);
    }
    let zone = tz.parse::<Tz>().ok()?;
    let current = local_time(now, zone).ok()?;
    let raw = one_line(at?, usize::MAX)
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            _ => c,
        })
        .collect::<String>();
    static AT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?:(?:(\d{4})[-/.年])?(\d{1,2})[-/.月](\d{1,2})日?[ T]*)?(\d{1,2})[:：点时](\d{1,2})?分?(?::\d{1,2})?$"
    ).unwrap()
    });
    let Some(parts) = AT.captures(&raw) else {
        // 兼容带小数秒或时区后缀的 ISO 日期。按 Bot 的本地钟点解释，忽略后缀的偏移。
        if !raw.contains(['T', '-']) {
            return None;
        }
        let local = DateTime::parse_from_rfc3339(&raw)
            .ok()
            .map(|v| v.naive_local())
            .or_else(|| raw.replace(' ', "T").parse::<NaiveDateTime>().ok())
            .or_else(|| raw.parse::<NaiveDate>().ok()?.and_hms_opt(0, 0, 0))?;
        return timestamp(zone, local, false);
    };
    let hour = parts[4].parse().ok()?;
    let minute = parts.get(5).map_or(Some(0), |m| m.as_str().parse().ok())?;
    if parts.get(2).is_some() {
        let month = parts[2].parse().ok()?;
        let day = parts[3].parse().ok()?;
        let on = |year| {
            timestamp(
                zone,
                NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?,
                false,
            )
        };
        if let Some(year) = parts.get(1) {
            return on(year.as_str().parse().ok()?);
        }
        let first = on(current.year())?;
        return if first > now {
            Some(first)
        } else {
            on(current.year() + 1)
        };
    }
    let today = current.date_naive().and_hms_opt(hour, minute, 0)?;
    let fold = matches!(zone.from_local_datetime(&current.naive_local()), LocalResult::Ambiguous(_,late) if late==current);
    let first = timestamp(zone, today, fold)?;
    if first > now {
        Some(first)
    } else {
        timestamp(zone, today.checked_add_days(chrono::Days::new(1))?, false)
    }
}

pub fn check_when(due: Option<f64>, now: f64) -> Result<f64, &'static str> {
    let due = due
        .filter(|v| v.is_finite() && now.is_finite())
        .ok_or("时间没看懂")?;
    if due < now + MIN_AHEAD {
        Err("这个时间已经过了")
    } else if due > now + MAX_AHEAD {
        Err("最远只能设到一年以后")
    } else {
        Ok(due)
    }
}

pub fn span_text(seconds: f64) -> String {
    let seconds = seconds.max(0.);
    if seconds < 60. {
        return format!("{} 秒", seconds as u64);
    }
    let minutes = (seconds / 60.).round_ties_even() as u64;
    if minutes < 60 {
        return format!("{minutes} 分钟");
    }
    let hours = minutes / 60;
    let (mut text, n, unit) = if hours < 24 {
        (format!("{hours} 小时"), minutes % 60, "分钟")
    } else {
        (format!("{} 天", hours / 24), hours % 24, "小时")
    };
    if n > 0 {
        text.push_str(&format!(" {n} {unit}"));
    }
    text
}

pub fn when_text(due: f64, now: f64, tz: &str) -> String {
    let Ok(zone) = tz.parse::<Tz>() else {
        return "时间无效".into();
    };
    let (Ok(when), Ok(today)) = (local_time(due, zone), local_time(now, zone)) else {
        return "时间无效".into();
    };
    let year = if when.year() == today.year() {
        String::new()
    } else {
        format!("{}-", when.year())
    };
    let week =
        ['一', '二', '三', '四', '五', '六', '日'][when.weekday().num_days_from_monday() as usize];
    let mut result = format!(
        "{year}{} 周{week} {}",
        when.format("%m-%d"),
        when.format("%H:%M")
    );
    if due > now {
        result.push_str(&format!("（{}后）", span_text(due - now)));
    }
    result
}
