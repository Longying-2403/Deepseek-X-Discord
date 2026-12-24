//! 管理命令列出来的内容，附上限和该注意的事。和 Python 版说的一样。
use super::{Context, Room, Scope, id, memory_line, reminder_line, rows, status::on};
use crate::{
    discord::naming::{others, safe},
    engine::Engine,
    store::MemoryStore,
};
use rusqlite::Result;
use serde_json::Value;

pub(super) fn areas(e: &Engine<'_>, guild: &Value, room: Room) -> String {
    let mark = |ok| {
        if ok { "✅ 允许" } else { "🚫 禁止" }
    };
    let root = Room {
        guild_id: room.guild_id,
        ..Room::default()
    };
    let own = |g| {
        let set = e.settings.overrides(Scope::Guild(g));
        set.contains_key("enabled")
    };
    let from = if room.guild_id.is_some_and(own) {
        "单独设置"
    } else {
        "默认"
    };
    let (mut found, mut talking) = (Vec::new(), Vec::new());
    for ch in rows(&guild["channels"]).chain(rows(&guild["threads"])) {
        let Some(cid) = id(&ch["id"]) else { continue };
        // 类别按它在频道栏里的位置排在前面。
        let (scope, name, order) = if ch["type"] == 4 {
            let name = safe(ch["name"].as_str().unwrap_or("没有名字"));
            let order = ch["position"].as_i64().unwrap_or(0);
            (Scope::Category(cid), format!("类别「{name}」"), order)
        } else {
            (Scope::Channel(cid), format!("<#{cid}>"), i64::MAX)
        };
        let set = e.settings.overrides(scope);
        if let Some(ok) = set.get("enabled").and_then(Value::as_bool) {
            found.push((order, format!("{name}：{}", mark(ok))));
        }
        if set.get("proactive").and_then(Value::as_bool) == Some(true) {
            talking.push((order, name));
        }
    }
    found.sort_by_key(|r| r.0);
    talking.sort_by_key(|r| r.0);
    let mut lines = vec![
        "**它会在哪里回应**".to_owned(),
        format!("全服务器：{}（{from}）", mark(on(e, root, "enabled"))),
    ];
    if found.is_empty() {
        lines.push("（没有单独设置过的类别或频道）".into());
    }
    lines.extend(found.into_iter().map(|r| r.1));
    if on(e, root, "proactive") {
        lines.push("主动发言：全服务器默认开".into());
    } else if !talking.is_empty() {
        let names: Vec<_> = talking.into_iter().map(|r| r.1).collect();
        lines.push(format!("主动发言开着的地方：{}", names.join("、")));
    }
    lines.push("（帖子跟着所在频道走；频道的设置优先于类别，类别优先于全服务器）".into());
    lines.join("\n")
}

pub(super) fn memories(
    e: &Engine<'_>,
    ctx: &Context<'_>,
    memory: &MemoryStore,
    gid: i64,
) -> Result<String> {
    let entries = memory.entries(ctx.db.memory_scope(gid)?)?;
    let (n, limit) = (entries.len(), ctx.cfg.engine.memory_max_entries);
    let others = others(e, ctx.db, gid)?;
    let mut lines = vec![format!("**长期记忆**（{n} / {limit} 条）")];
    if !others.is_empty() {
        lines.push(format!(
            "这个服务器和{}连成了一组，长期记忆是组里共用的：在这里改，那边也跟着变。",
            others.join("、")
        ));
    }
    let borrowed = entries.iter().any(|m| m.origin.is_some_and(|g| g != gid));
    if n > limit {
        let tidy = if others.is_empty() {
            "整理记忆时它会合并、删掉旧的，也可以在这里删几条"
        } else {
            "整理记忆时它不会为了腾地方删别的服务器记的，最好在这里删几条"
        };
        lines.push(format!(
            "⚠️ 超过上限了：删到 {} 条以内才能再记新的。{tidy}。",
            limit.saturating_sub(1)
        ));
    } else if n == limit && borrowed && !others.is_empty() {
        lines.push("⚠️ 记满了：整理记忆时它只合并、删掉这个服务器自己记的，腾不出地方就记不进新的，可以在这里删几条。".into());
    }
    if entries.is_empty() {
        lines.push(
            "还没有。聊天时有人叫它记住群里的事，或者它整理聊天时觉得值得记，就会记在这里。".into(),
        );
    }
    lines.extend(entries.iter().map(|m| memory_line(m, e, gid)));
    let root = Room {
        guild_id: Some(gid as u64),
        ..Room::default()
    };
    if !on(e, root, "long_memory") {
        lines.push(
            "⚠️ 这个服务器关掉了长期记忆：`/dsadmin 设置 参数:长期记忆 值:开 范围:全服务器` 打开"
                .into(),
        );
    }
    Ok(lines.join("\n"))
}

pub(super) fn reminders(ctx: &Context<'_>, gid: i64) -> Result<String> {
    let all = ctx.db.guild_reminders(gid)?;
    let mut lines = vec![format!(
        "**这个服务器的提醒**（{} / {} 条；只列到点在频道里说的）",
        all.len(),
        ctx.cfg.engine.remind_max_per_server
    )];
    for (n, r) in all.iter().enumerate() {
        lines.push(format!("({}) {}", n + 1, reminder_line(r, ctx)));
    }
    lines.push(if all.is_empty() {
        "现在没有。群友叫它时说“明天九点提醒我……”就能设；不想让这里设提醒：`/dsadmin 设置 参数:提醒 值:关`。".into()
    } else {
        "取消某一条：`/dsadmin 提醒 取消`。".into()
    });
    Ok(lines.join("\n"))
}

pub(super) fn memes(e: &Engine<'_>, ctx: &Context<'_>, gid: u64) -> String {
    let (shared, own): (Vec<_>, Vec<_>) =
        (super::memes(ctx).entries(gid).into_values()).partition(|m| m.shared);
    let names = |all: &[crate::files::Meme], none: String| {
        if all.is_empty() {
            return none;
        }
        let names: Vec<_> = all.iter().map(|m| safe(&m.name)).collect();
        names.join("、")
    };
    let mut lines = vec![
        format!(
            "**表情包库**（本服务器 {} 张 · 通用 {} 张）",
            own.len(),
            shared.len()
        ),
        format!(
            "本服务器：{}",
            names(&own, "还没有（用 `/dsadmin 表情包 上传` 加）".into())
        ),
        format!(
            "通用：{}",
            names(
                &shared,
                format!(
                    "没有（bot 主人可以在 NAS 上的 `{}/` 里放图）",
                    ctx.cfg.bot.meme_dir
                )
            )
        ),
    ];
    let root = Room {
        guild_id: Some(gid),
        ..Room::default()
    };
    if !on(e, root, "images") {
        lines.push(
            "⚠️ 这个服务器关掉了发图：`/dsadmin 设置 参数:发图 值:开 范围:全服务器` 打开".into(),
        );
    }
    lines.join("\n")
}
