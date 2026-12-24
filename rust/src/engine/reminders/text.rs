use super::{span_text, when_text};
use crate::{
    store::reminders::Reminder,
    textutil::{is_space, one_line},
};
use regex::Regex;
use std::sync::LazyLock;

pub fn clean(text: &str, limit: usize) -> String {
    static MENTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<@[!&]?\d+>").unwrap());
    let one = one_line(text, usize::MAX)
        .replace("@everyone", "@\u{200b}everyone")
        .replace("@here", "@\u{200b}here");
    MENTION
        .replace_all(&one, "")
        .trim_matches(is_space)
        .chars()
        .take(limit)
        .collect()
}

pub fn whom_text(r: &Reminder, you: Option<i64>) -> String {
    if r.targets.is_empty() {
        return "你".into();
    }
    r.targets
        .iter()
        .map(|(uid, name)| {
            if Some(*uid) == you {
                "你"
            } else {
                name.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

pub fn where_text(r: &Reminder) -> String {
    if r.private || r.dm {
        "私信".into()
    } else {
        format!("<#{}>", r.channel_id)
    }
}

pub fn describe(r: &Reminder, now: f64, tz: &str, you: Option<i64>) -> String {
    let place = if r.dm || r.private {
        "发私信"
    } else {
        "在这个频道"
    };
    format!(
        "{} {place}提醒{}：{}",
        when_text(r.due_at, now, tz),
        whom_text(r, you),
        r.text
    )
}

pub fn fire_text(r: &Reminder, now: f64, by_dm: bool, guild_name: &str, fallback: bool) -> String {
    let owner_only = matches!(r.targets.as_slice(),[(id,_)] if *id==r.owner_id);
    let mut result = String::from("⏰ ");
    if !by_dm {
        for (uid, _) in &r.targets {
            result.push_str(&format!("<@{uid}> "));
        }
    }
    match r.say.as_deref().filter(|s| !s.is_empty()) {
        Some(text) => result.push_str(text),
        None => result.push_str(&format!("提醒：{}", r.text)),
    }
    if by_dm {
        if !r.private {
            let server = if guild_name.is_empty() {
                String::new()
            } else {
                format!("在「{guild_name}」")
            };
            if owner_only {
                result.push_str(&format!("（你{server}让我提醒的）"));
            } else {
                result.push_str(&format!("（{} {server}让我提醒你的）", r.owner_name));
            }
        }
    } else {
        if !owner_only {
            result.push_str(&format!("（{} 让我提醒的）", r.owner_name));
        }
        if fallback {
            result.push_str("（私信发不出去，在这里说）");
        }
    }
    let late = now - r.due_at;
    if late >= 120. {
        result.push_str(&format!("（晚了 {}，刚才我不在线）", span_text(late)));
    }
    result
}

pub fn button_id(ok: bool, rid: i64) -> String {
    format!("dsr:{}:{rid}", if ok { "ok" } else { "no" })
}

pub fn parse_button(custom_id: &str) -> Option<(bool, i64)> {
    let (op, rid) = custom_id.strip_prefix("dsr:")?.split_once(':')?;
    let ok = match op {
        "ok" => true,
        "no" => false,
        _ => return None,
    };
    if !rid.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((ok, rid.parse().ok()?))
}
