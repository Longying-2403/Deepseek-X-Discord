use super::{Context, Engine, Interaction, choices, reply};
use crate::{
    engine::reminders::{KEEP_SECONDS, when_text, where_text, whom_text},
    store::{memories::DmMemory, reminders::Reminder},
    textutil::{one_line, split_for_discord},
};
use rusqlite::Result;
use serde_json::{Value, json};

fn entry(m: &DmMemory) -> String {
    let mark = if m.sensitive {
        "〔敏感〕"
    } else if m.shared_as.is_some() {
        "〔可共享〕"
    } else {
        ""
    };
    format!("({}) {}{mark}", m.no, m.text)
}

fn mine(i: &Interaction, ctx: &Context<'_>) -> Result<Vec<Reminder>> {
    ctx.db
        .reminders_of(i.user as i64, Some(ctx.now - KEEP_SECONDS))
}

pub(super) fn reminder_label(r: &Reminder, i: &Interaction, ctx: &Context<'_>) -> String {
    let state = match r.status.as_str() {
        "uncertain" => "〔投递待核对，请查看目标频道或私信〕",
        "missed" => "〔错过了：到点时它不在线〕",
        _ => "",
    };
    format!(
        "{} · {} · 提醒{}，{}{state}",
        when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone),
        where_text(r),
        whom_text(r, Some(i.user as i64)),
        r.text
    )
}

pub(super) fn autocomplete(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let key = i.focus.as_deref().unwrap_or_default();
    let value = &i.options[key];
    let words = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
        .trim()
        .to_lowercase();
    let mut items = Vec::new();
    let mut push = |label: String, value: Value| {
        if items.len() < 25 && label.to_lowercase().contains(&words) {
            items.push(json!({"name":one_line(&label,100),"value":value}));
        }
    };
    match (i.path.as_str(), key) {
        ("服务器", "服务器") => {
            for (id, name) in ctx.guilds {
                push(name.clone(), id.to_string().into());
            }
        }
        ("记忆", "编号") => {
            if let Some(memory) = e.memory {
                for m in memory.dm_entries(i.user as i64)? {
                    push(entry(&m), m.no.into());
                }
            }
        }
        ("提醒 取消", "编号") => {
            for (idx, r) in mine(i, ctx)?.iter().enumerate() {
                if r.status != "uncertain" {
                    push(
                        format!("{}. {}", idx + 1, reminder_label(r, i, ctx)),
                        r.id.into(),
                    );
                }
            }
        }
        _ => {}
    }
    Ok(choices(items))
}

/// 只在按钮上放页码和发起人。每次翻页重新读取，避免保留已撤回的记忆。
fn page(i: &Interaction, kind: &str, index: usize, body: &str) -> Value {
    let pages = split_for_discord(body, 1850);
    let Some(text) = pages.get(index) else {
        return reply("该页已经不存在，请重新查看。");
    };
    let mut msg = reply(text);
    if pages.len() > 1 {
        let button = |label: &str, at: usize| {
            json!({"type":2,"style":2,"label":label,
            "custom_id":format!("ds:page:{kind}:{}:{at}",i.user)})
        };
        let mut buttons = Vec::new();
        if index > 0 {
            buttons.push(button("上一页", index - 1));
        }
        if index + 1 < pages.len() {
            buttons.push(button("下一页", index + 1));
        }
        msg["data"]["components"] = json!([{"type":1,"components":buttons}]);
        msg["data"]["content"] = format!("{text}\n第 {} / {} 页", index + 1, pages.len()).into();
    }
    if i.kind == 3 {
        msg["type"] = 7.into();
        msg["data"].as_object_mut().unwrap().remove("flags");
        if msg["data"]["components"].is_null() {
            msg["data"]["components"] = json!([]);
        }
    }
    msg
}

pub(super) fn flip(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let fields = i.custom_id.split(':').collect::<Vec<_>>();
    let ["ds", "page", kind, actor, index] = fields.as_slice() else {
        return Ok(reply("请重新查看列表。"));
    };
    if actor.parse::<u64>().ok() != Some(i.user) {
        return Ok(reply("只能查看自己的列表。"));
    }
    let Ok(index) = index.parse::<usize>() else {
        return Ok(reply("页码无效。"));
    };
    match *kind {
        "memory" => memory_page(i, e, ctx, index),
        "reminders" => reminders(i, ctx, index),
        _ => Ok(reply("请重新查看列表。")),
    }
}

pub(super) fn reminders(i: &Interaction, ctx: &Context<'_>, index: usize) -> Result<Value> {
    let mine = mine(i, ctx)?;
    let active = mine.iter().filter(|r| r.status == "set").count();
    let mut lines = vec![format!(
        "**你的提醒**（{active} / {} 条）",
        ctx.cfg.engine.remind_max_per_person
    )];
    for (n, r) in mine.iter().enumerate() {
        lines.push(format!("({}) {}", n + 1, reminder_label(r, i, ctx)));
    }
    lines.push(
        if mine.is_empty() {
            "还没有提醒。请在聊天中说明时间和内容，点确认后才会设定。"
        } else {
            "可用 /ds-dm 提醒 取消 选择要取消的提醒。"
        }
        .into(),
    );
    Ok(page(i, "reminders", index, &lines.join("\n")))
}

fn memory_page(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>, index: usize) -> Result<Value> {
    let Some(memory) = e.memory else {
        return Ok(reply("私信记忆没有启用。"));
    };
    let entries = memory.dm_entries(i.user as i64)?;
    let mut lines = vec![format!(
        "**你的私信记忆**（{} / {} 条）",
        entries.len(),
        ctx.cfg.engine.dm_memory_max_entries
    )];
    if entries.is_empty() {
        lines.push("还没有。".into());
    }
    lines.extend(entries.iter().map(entry));
    lines.push("敏感记忆只用于私信。其他记忆在服务器里叫它时也可能用上。标记为可共享的内容，它还可以自己提起。".into());
    Ok(page(i, "memory", index, &lines.join("\n")))
}

pub(super) fn memory(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let Some(memory) = e.memory else {
        return Ok(reply("私信记忆没有启用。"));
    };
    let actor = i.user as i64;
    let op = i.options["操作"].as_str().unwrap_or("view");
    if op == "clear" {
        let n = e.clear_dm_memory(actor, ctx.now)?;
        return Ok(reply(format!(
            "已清空你的 {n} 条私信记忆。整理时不会从旧聊天中重新记入。"
        )));
    }
    let Some(no) = i.options["编号"].as_i64() else {
        if op == "view" {
            return memory_page(i, e, ctx, 0);
        }
        return Ok(reply("请选择要操作的记忆编号。"));
    };
    let Some(current) = memory.dm_get(actor, no)? else {
        return Ok(reply("找不到这条私信记忆。"));
    };
    let text = match op {
        "view" => entry(&current),
        "delete" => {
            e.delete_dm_memory(actor, no)?;
            format!("已删除第 {no} 条。")
        }
        "share" if current.sensitive => {
            format!("第 {no} 条是敏感记忆。请先设为不敏感，再决定是否共享。")
        }
        "share" | "unshare" => {
            let name = one_line(&i.display_name, 32);
            let share = op == "share";
            e.share_dm_memory(actor, no, share.then_some(name.as_str()))?;
            if share {
                format!(
                    "第 {no} 条已设为可共享。它可以在私信绑定的服务器及其服务器组内主动提起这条记忆，频道里的人都看得到。"
                )
            } else {
                format!("第 {no} 条已取消共享。你在服务器中叫它时仍可能用到这条不敏感的记忆。")
            }
        }
        "private" | "public" => {
            let hidden = op == "private";
            e.edit_dm_memory(actor, no, None, Some(hidden), ctx.now)?;
            if hidden {
                format!("第 {no} 条已设为敏感，只用于私信。")
            } else {
                format!("第 {no} 条已设为不敏感，在服务器中叫它时也可能用上。")
            }
        }
        _ => "请选择有效的操作。".into(),
    };
    Ok(reply(text))
}
