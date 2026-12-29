//! /ds 面板里一条一条列出来的东西：私信记忆和提醒。
use super::{Context, Engine, Interaction, id, scope};
use crate::{
    discord::{
        pages::{self, List, tag},
        ui::{self, Style, Tone},
    },
    engine::reminders::{KEEP_SECONDS, when_text, where_text, whom_text},
    store::{memories::DmMemory, reminders::Reminder},
    textutil::discord_safe,
};
use rusqlite::Result;
use serde_json::Value;

fn button(what: &str, label: &str, style: Style) -> Value {
    ui::button(id(what), label, style)
}

fn mark(m: &DmMemory) -> &'static str {
    if m.sensitive {
        "〔敏感〕"
    } else if m.shared_as.is_some() {
        "〔可共享〕"
    } else {
        ""
    }
}

pub(super) fn memories(
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    page: usize,
    notice: &str,
) -> Result<Vec<Value>> {
    let Some(memory) = e.memory else {
        return Ok(vec![
            pages::head("我的私信记忆", notice, ""),
            ui::text("私信记忆没有启用。"),
            ui::row(vec![pages::back(super::PREFIX)]),
        ]);
    };
    let user = i.user as i64;
    let all = memory.dm_entries(user)?;
    let mut about = vec![
        "-# 〔敏感〕的只在私信里用。其余的你在服务器里叫它时也可能用上，标成〔可共享〕的它还会自己提起。".to_owned(),
    ];
    if let Some((home, _)) = ctx.db.dm_home(user)?
        && e.settings.get("dm_memory", scope(home as u64)) != Some(&Value::Bool(true))
    {
        about
            .push("⚠️ 私信用的那个服务器关掉了私信记忆：现在不记新的，已有的还能在这里管。".into());
    }
    let mut buttons = Vec::new();
    if !all.is_empty() {
        buttons.push(button("mem-clear", "全部清空", Style::Danger));
    }
    let list = List {
        verb: "mem",
        title: format!(
            "我的私信记忆 · {} / {} 条",
            all.len(),
            ctx.cfg.engine.dm_memory_max_entries
        ),
        about,
        lines: (all.iter())
            .map(|m| format!("({}) {}{}", m.no, discord_safe(&m.text), mark(m)))
            .collect(),
        picks: (all.iter())
            .map(|m| {
                (
                    m.no.to_string(),
                    format!("({}) {}{}", m.no, mark(m), m.text),
                )
            })
            .collect(),
        hint: "选一条看全文、改标记，或者删掉",
        empty: "还没有。私信里聊到的、你们之间的事，它会记在这里；也可以在私信里叫它“记住……”。",
        buttons,
        ..List::default()
    };
    Ok(list.view(super::PREFIX, page, notice))
}

/// 点开的一条。敏感的不能共享，所以先改成不敏感才有共享那个按钮。
pub(super) fn memory(
    i: &Interaction,
    e: &Engine<'_>,
    no: i64,
    page: usize,
    notice: &str,
) -> Result<Option<Vec<Value>>> {
    let Some(memory) = e.memory else {
        return Ok(None);
    };
    Ok(memory.dm_get(i.user as i64, no)?.map(|m| {
        let act = |verb: &str, label: &str, style| {
            button(
                &format!("{verb}:{no}:{}:{page}", tag(&m.text)),
                label,
                style,
            )
        };
        let (about, mut acts) = if m.sensitive {
            (
                "敏感：只在私信里用。",
                vec![act("mem-show", "设为不敏感", Style::Plain)],
            )
        } else if m.shared_as.is_some() {
            (
                "可共享：它在私信用的服务器（和它连成一组的）里可能自己提起，频道里的人都看得到。",
                vec![
                    act("mem-keep", "取消共享", Style::Plain),
                    act("mem-hide", "设为敏感", Style::Plain),
                ],
            )
        } else {
            (
                "不敏感：你在服务器里叫它时也可能用上，但它不会自己提起。",
                vec![
                    act("mem-share", "设为可共享", Style::Plain),
                    act("mem-hide", "设为敏感", Style::Plain),
                ],
            )
        };
        acts.push(act("mem-del", "删掉这条", Style::Danger));
        pages::opened(
            &format!("私信记忆 · 第 {no} 条"),
            notice,
            &format!("{}\n-# {about}", discord_safe(&m.text)),
            &id(&format!("mem:{page}")),
            acts,
        )
    }))
}

/// 现在这些私信记忆的指纹。确认清空以前变过的话，就不清。
pub(super) fn fingerprint(i: &Interaction, e: &Engine<'_>) -> Result<String> {
    let all = match e.memory {
        Some(memory) => memory.dm_entries(i.user as i64)?,
        None => Vec::new(),
    };
    let texts: Vec<_> = (all.iter())
        .map(|m| format!("{} {}", m.no, m.text))
        .collect();
    Ok(tag(&texts.join("\n")))
}

pub(super) fn clear_sure(i: &Interaction, e: &Engine<'_>) -> Result<Option<Value>> {
    let count = match e.memory {
        Some(memory) => memory.dm_entries(i.user as i64)?.len(),
        None => 0,
    };
    if count == 0 {
        return Ok(None);
    }
    let blocks = pages::confirm(
        "清空私信记忆？",
        &format!("你的 {count} 条私信记忆会全部删掉，找不回来。整理时也不会从旧聊天里重新记回来。"),
        (&id("mem:0"), "‹ 不清空，返回"),
        (&id(&format!("mem-sure:{}", fingerprint(i, e)?)), "确认清空"),
    );
    Ok(Some(ui::panel(true, Tone::Danger, blocks)))
}

pub(super) fn mine(i: &Interaction, ctx: &Context<'_>) -> Result<Vec<Reminder>> {
    (ctx.db).reminders_of(i.user as i64, Some(ctx.now - KEEP_SECONDS))
}

pub(super) fn reminder_line(r: &Reminder, i: &Interaction, ctx: &Context<'_>) -> String {
    let state = match r.status.as_str() {
        "uncertain" => "〔不确定发出去没有，去那边看一眼〕",
        "missed" => "〔错过了：到点时它不在线〕",
        _ => "",
    };
    format!(
        "({}) {} · {} · 提醒{}：{}{state}",
        r.id,
        when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone),
        where_text(r),
        discord_safe(&whom_text(r, Some(i.user as i64))),
        discord_safe(&r.text)
    )
}

pub(super) fn reminders(
    i: &Interaction,
    ctx: &Context<'_>,
    page: usize,
    notice: &str,
) -> Result<Vec<Value>> {
    let all = mine(i, ctx)?;
    let active = all.iter().filter(|r| r.status == "set").count();
    let list = List {
        verb: "rem",
        title: format!(
            "我的提醒 · {active} / {} 条",
            ctx.cfg.engine.remind_max_per_person
        ),
        about: vec!["-# 私信里设的、各个服务器里设的都在这里。".into()],
        lines: all.iter().map(|r| reminder_line(r, i, ctx)).collect(),
        picks: (all.iter())
            .map(|r| {
                let when = when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone);
                (r.id.to_string(), format!("({}) {when} {}", r.id, r.text))
            })
            .collect(),
        hint: "选一条来取消",
        empty: "还没有。叫它“明天九点提醒我……”就能设，它会先给你看一张卡，点了确认才算数。",
        buttons: Vec::new(),
        ..List::default()
    };
    Ok(list.view(super::PREFIX, page, notice))
}

pub(super) fn reminder(
    i: &Interaction,
    ctx: &Context<'_>,
    no: i64,
    page: usize,
) -> Result<Option<Vec<Value>>> {
    let all = mine(i, ctx)?;
    Ok(all.iter().find(|r| r.id == no).map(|r| {
        let act = |label| button(&format!("rem-del:{no}:{page}"), label, Style::Danger);
        let (title, acts) = match r.status.as_str() {
            "set" => ("取消这条提醒？", vec![act("取消提醒")]),
            "missed" => ("错过的提醒", vec![act("不用再列出来")]),
            _ => ("不确定发出去没有的提醒", Vec::new()),
        };
        let list = id(&format!("rem:{page}"));
        pages::opened(title, "", &reminder_line(r, i, ctx), &list, acts)
    }))
}
