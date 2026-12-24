//! 点歌、提醒、桌面操作的数据校验和每轮去重，解析阶段不调用任何服务。

use super::fields::*;
use super::{Action, DesktopOp, MAX_QUERY_CHARS, MusicOp, ReminderOp, Removal};
use serde_json::Value;

const MAX_MUSIC: usize = 3;
const MAX_REMOVE: usize = 10;
const MAX_REMINDS: usize = 3;
const MAX_REMIND_NAMES: usize = 20;
const MAX_DESKTOP: usize = 3;

fn removals(item: &Value, query: Option<String>) -> Vec<Removal> {
    // 模型同时给出歌名和编号时优先歌名，以免队列变化后删错。
    if let Some(name) = query {
        return vec![Removal::Query(name)];
    }
    let values = non_null(item, &["index", "number", "no", "position", "n"]);
    let mut numbers = Vec::new();
    let mut words = Vec::new();
    for value in list(values).iter().take(MAX_REMOVE) {
        if let Some(n) = number(value) {
            numbers.push(Removal::Index(n));
        } else if let Some(raw) = value.as_str() {
            let name = single_line(raw, MAX_QUERY_CHARS);
            if !name.is_empty() {
                words.push(Removal::Query(name));
            }
        }
    }
    numbers.extend(words);
    if numbers.is_empty() {
        numbers.push(Removal::Latest);
    }
    numbers
}

pub(super) fn music(actions: &mut Vec<Action>, item: &Value, to: Option<i32>) {
    let raw = word(first(item, &["op", "action", "do"]));
    let query = text_field(
        item,
        &["query", "song", "q", "url", "link", "name", "title", "text"],
    );
    let op = match raw.as_str() {
        "remove" | "delete" | "del" | "drop" | "unqueue" | "dequeue" | "删除" | "删" | "删歌"
        | "移除" | "去掉" => {
            let mut count = actions
                .iter()
                .filter(|a| {
                    matches!(
                        a,
                        Action::Music {
                            op: MusicOp::Remove(_),
                            ..
                        }
                    )
                })
                .count();
            for removal in removals(item, query) {
                if count >= MAX_REMOVE {
                    break;
                }
                let action = Action::Music {
                    to,
                    op: MusicOp::Remove(removal),
                };
                if !actions.contains(&action) {
                    actions.push(action);
                    count += 1;
                }
            }
            return;
        }
        "" | "play" | "add" | "enqueue" | "queue_add" | "点歌" | "放" | "播放" => {
            let Some(query) = query else { return };
            MusicOp::Play(query)
        }
        "queue" | "list" | "now" | "now_playing" | "nowplaying" | "status" | "队列"
        | "在放什么" => query.map_or(MusicOp::Queue, MusicOp::Play),
        "skip" | "next" | "切歌" | "下一首" | "跳过" => MusicOp::Skip,
        "pause" | "暂停" => MusicOp::Pause,
        "resume" | "continue" | "unpause" | "继续" => MusicOp::Resume,
        "stop" | "leave" | "disconnect" | "停止" | "停" | "离开" => MusicOp::Stop,
        "clear" | "clear_queue" | "clearqueue" | "empty" | "清空" | "清空队列" | "清掉" => {
            MusicOp::Clear
        }
        _ => return,
    };
    let mut plays = 0;
    for action in actions.iter() {
        if let Action::Music { op: other, .. } = action {
            if other == &op {
                return;
            }
            if matches!(other, MusicOp::Play(_)) {
                plays += 1;
            }
        }
    }
    if plays < MAX_MUSIC || !matches!(op, MusicOp::Play(_)) {
        actions.push(Action::Music { to, op });
    }
}

pub(super) fn desktop(actions: &mut Vec<Action>, item: &Value, to: Option<i32>) {
    let Some(target) = text_field(item, &["target", "app", "program", "name", "url", "link"])
    else {
        return;
    };
    let op = match word(first(item, &["op", "action"])).as_str() {
        "open" | "launch" | "start" | "run" | "打开" | "开" | "启动" => DesktopOp::Open,
        "close" | "quit" | "exit" | "kill" | "stop" | "关" | "关掉" | "关闭" => {
            DesktopOp::Close
        }
        "url" | "browse" | "open_url" | "link" | "网址" | "网页" => DesktopOp::Url,
        _ if ["http://", "https://"]
            .iter()
            .any(|s| target.to_ascii_lowercase().starts_with(s)) =>
        {
            DesktopOp::Url
        }
        _ => return,
    };
    let mut count = 0;
    for action in actions.iter() {
        if let Action::Desktop {
            target: other,
            op: other_op,
            ..
        } = action
        {
            if *other_op == op && *other == target {
                return;
            }
            count += 1;
        }
    }
    if count < MAX_DESKTOP {
        actions.push(Action::Desktop { to, op, target });
    }
}

fn remind_names(value: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for s in list(value).iter().filter_map(Value::as_str) {
        let name = take(trim(trim(s).trim_start_matches(['@', '＠', ' '])), 64).to_owned();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
            if names.len() == MAX_REMIND_NAMES {
                break;
            }
        }
    }
    names
}

// Python float() 还接受全角数字、数字之间的下划线。
// 相对时间优先于 at，不能因为输入法的区别而换成绝对时间。
fn relative_minutes(value: &Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    crate::textutil::normalize_number(value.as_str()?)?
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
}

pub(super) fn remind(actions: &mut Vec<Action>, item: &Value, to: Option<i32>) {
    if actions
        .iter()
        .filter(|a| matches!(a, Action::Remind { .. }))
        .count()
        >= MAX_REMINDS
    {
        return;
    }
    let raw = word(first(item, &["op", "action"]));
    let at = first(item, &["at", "time", "when"]);
    let minutes = non_null(item, &["in_minutes", "minutes", "in", "after_minutes"]);
    let text = first(item, &["text", "content", "what"])
        .as_str()
        .map(|s| single_line(s, 500));
    let op = match raw.as_str() {
        "cancel" | "delete" | "remove" | "del" | "取消" | "删除" | "删" => {
            ReminderOp::Cancel(text)
        }
        "list" | "show" | "view" | "查看" | "列表" => ReminderOp::List(text),
        "" if at.is_null() && minutes.is_null() => return,
        "" | "add" | "set" | "new" | "create" | "设" | "设置" | "添加" => {
            let Some(text) = text.filter(|s| !s.is_empty()) else {
                return;
            };
            let minutes = relative_minutes(minutes);
            let at = if minutes.is_none() {
                match at {
                    Value::String(s) => Some(take(trim(s), 40).into()),
                    Value::Number(n) if !n.is_f64() => Some(n.to_string()),
                    _ => None,
                }
            } else {
                None
            };
            let who = remind_names(first(item, &["who", "users", "mention"]));
            let dm = first(item, &["dm", "where"]);
            let say = first(item, &["say", "message"])
                .as_str()
                .map(|s| single_line(s, 500))
                .filter(|s| !s.is_empty());
            ReminderOp::Add {
                text,
                at,
                minutes,
                who,
                dm: affirmative(dm) || matches!(word(dm).as_str(), "dm" | "私信"),
                say,
            }
        }
        _ => return,
    };
    if matches!(op, ReminderOp::Add { .. })
        || !actions
            .iter()
            .any(|a| matches!(a, Action::Remind {op: other, ..} if *other == op))
    {
        actions.push(Action::Remind { to, op });
    }
}
