//! 面板里一条一条列出来的东西：长期记忆、兴趣、提醒、表情包，还有哪些地方会回应。
use super::{
    Context, Room, Scope, id, interest_label, memory_line, origin, panel::At, panel::head,
    panel::tag, reminder_line, rows, status::on,
};
use crate::{
    config::AppConfig,
    discord::{
        naming::{others, safe},
        ui::{self, Style},
    },
    engine::{
        Engine,
        reminders::{when_text, whom_text},
    },
    textutil::{discord_safe, one_line},
};
use rusqlite::Result;
use serde_json::{Value, json};
use std::ops::Range;

/// 一页最多几条、几个字。选单最多 25 项，整个面板最多 4000 个字，标题和提示也算在里面。
const PAGE_ITEMS: usize = 20;
const PAGE_CHARS: usize = 2600;
/// 列表里一条最多显示几个字，点开能看全文。
const LINE_CHARS: usize = 300;

/// 分页。每次都重新查过再分，页数变少了就退回最后一页。
fn paged(lines: &[String], page: usize) -> (Range<usize>, usize, usize) {
    let (mut starts, mut chars) = (vec![0], 0);
    for (n, line) in lines.iter().enumerate() {
        let size = line.chars().count() + 1;
        let start = *starts.last().unwrap();
        if n > start && (n - start == PAGE_ITEMS || chars + size > PAGE_CHARS) {
            starts.push(n);
            chars = 0;
        }
        chars += size;
    }
    let page = page.min(starts.len() - 1);
    let end = starts.get(page + 1).copied().unwrap_or(lines.len());
    (starts[page]..end, page, starts.len())
}

/// 正文最后写第几页，只有一页就不写。
pub(super) fn numbered(text: &str, page: usize, pages: usize) -> Value {
    ui::text(if pages < 2 {
        text.to_owned()
    } else {
        format!("{text}\n-# 第 {} / {pages} 页", page + 1)
    })
}

/// 翻页的两个按钮，只有一页就不放。同一条消息里的编号不能重复，所以后面加上方向。
pub(super) fn turn(prefix: &str, verb: &str, page: usize, pages: usize) -> Vec<Value> {
    if pages < 2 {
        return Vec::new();
    }
    let button = |to: usize, way: &str, name: &str, off: bool| {
        let mut b = ui::button(format!("{prefix}{verb}:{to}:{way}"), name, Style::Plain);
        b["disabled"] = off.into();
        b
    };
    vec![
        button(page.saturating_sub(1), "back", "上一页", page == 0),
        button(page + 1, "next", "下一页", page + 1 == pages),
    ]
}

/// 列表页：上面是说明，中间一条一条列出来，下面选一条点开。
struct List<'a> {
    verb: &'a str,
    title: String,
    about: Vec<String>,
    lines: Vec<String>,
    /// 选单里每一条的编号和名字，和 lines 一一对应。
    picks: Vec<(String, String)>,
    hint: &'a str,
    empty: &'a str,
    buttons: Vec<Value>,
}

impl List<'_> {
    fn view(self, at: &At<'_>, page: usize, notice: &str) -> Vec<Value> {
        let lines: Vec<_> = (self.lines.iter().map(|l| one_line(l, LINE_CHARS))).collect();
        let (range, page, pages) = paged(&lines, page);
        let mut text = self.about;
        text.extend_from_slice(&lines[range.clone()]);
        if lines.is_empty() {
            text.push(self.empty.into());
        }
        let mut blocks = vec![
            head(&self.title, notice, ""),
            numbered(&text.join("\n"), page, pages),
        ];
        if !lines.is_empty() {
            let options = (self.picks[range].iter())
                .map(|(value, name)| ui::option(value, name, ""))
                .collect();
            let id = at.id(&format!("{}-pick:{page}", self.verb));
            blocks.push(ui::select(id, self.hint, options));
        }
        let mut buttons = vec![at.back()];
        buttons.extend(turn(&at.prefix(), self.verb, page, pages));
        buttons.extend(self.buttons);
        blocks.push(ui::row(buttons));
        blocks
    }
}

/// 点开的一条。红色按钮做完就回到原来那一页。
fn opened(at: &At<'_>, title: &str, text: String, list: &str, act: Value) -> Vec<Value> {
    vec![
        head(title, "", ""),
        ui::text(text),
        ui::row(vec![at.button(list, "‹ 返回列表", Style::Plain), act]),
    ]
}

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
    let mut lines = vec![format!(
        "全服务器：{}（{from}）",
        mark(on(e, root, "enabled"))
    )];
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
    lines.push("-# 帖子跟着所在频道走；频道的设置优先于类别，类别优先于全服务器".into());
    lines.join("\n")
}

pub(super) fn memories(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    page: usize,
    notice: &str,
) -> Result<Vec<Value>> {
    let gid = at.gid as i64;
    let Some(memory) = e.memory else {
        return Ok(vec![
            head("长期记忆", notice, ""),
            ui::text("长期记忆没有启用。"),
            ui::row(vec![at.back()]),
        ]);
    };
    let entries = memory.entries(ctx.db.memory_scope(gid)?)?;
    let (n, limit) = (entries.len(), ctx.cfg.engine.memory_max_entries);
    let others = others(e, ctx.db, gid)?;
    let mut about = Vec::new();
    if !others.is_empty() {
        about.push(format!(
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
        about.push(format!(
            "⚠️ 超过上限了：删到 {} 条以内才能再记新的。{tidy}。",
            limit.saturating_sub(1)
        ));
    } else if n == limit && borrowed && !others.is_empty() {
        about.push("⚠️ 记满了：整理记忆时它只合并、删掉这个服务器自己记的，腾不出地方就记不进新的，可以在这里删几条。".into());
    }
    if !on(e, at.level(Scope::Guild(at.gid)), "long_memory") {
        about.push("⚠️ 这个服务器关掉了长期记忆。要打开：回上一页，在「要改哪一项」里选「长期记忆」，范围选全服务器。".into());
    }
    let mut buttons = vec![at.button("mem-add", "添加", Style::Plain)];
    if n > 0 {
        buttons.push(at.button("mem-clear", "全部清空", Style::Danger));
    }
    let list = List {
        verb: "mem",
        title: format!("长期记忆 · {n} / {limit} 条"),
        about,
        lines: entries.iter().map(|m| memory_line(m, e, gid)).collect(),
        picks: (entries.iter())
            .map(|m| (m.no.to_string(), format!("({}) {}", m.no, m.text)))
            .collect(),
        hint: "选一条看全文，或者删掉",
        empty: "还没有。聊天时有人叫它记住群里的事，或者它整理聊天时觉得值得记，就会记在这里。",
        buttons,
    };
    Ok(list.view(at, page, notice))
}

pub(super) fn memory(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    no: i64,
    page: usize,
) -> Result<Option<Vec<Value>>> {
    let gid = at.gid as i64;
    let (Some(memory), scope) = (e.memory, ctx.db.memory_scope(gid)?) else {
        return Ok(None);
    };
    Ok(memory.get(scope, no)?.map(|m| {
        let whose = origin(&m, e, gid).map_or_else(String::new, |s| format!("\n-# {s}记的"));
        opened(
            at,
            &format!("长期记忆 · 第 {no} 条"),
            format!("{}{whose}", m.text),
            &format!("mem:{page}"),
            at.button(
                &format!("mem-del:{no}:{}:{page}", tag(&m.text)),
                "删掉这条",
                Style::Danger,
            ),
        )
    }))
}

pub(super) fn interests(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    page: usize,
    notice: &str,
) -> Result<Vec<Value>> {
    let mut all = ctx.db.interests(at.cid as i64)?;
    all.sort_by_key(|(_, kind, ..)| match kind.as_str() {
        "manual" => 0,
        "auto" => 1,
        _ => 2,
    });
    let mut about = vec!["它冒泡时拿这些话题去搜最近的新鲜事。只管这个频道。".to_owned()];
    if super::show(e, at.room, "bubble") == "关" {
        about.push("⚠️ 这个频道没开冒泡，现在用不上。".into());
    }
    let list = List {
        verb: "int",
        title: format!("<#{}> 的兴趣", at.cid),
        about,
        lines: (all.iter())
            .map(|(topic, kind, _, uses)| {
                let used = if *uses > 0 && kind != "blocked" {
                    format!("，搜过 {uses} 次")
                } else {
                    String::new()
                };
                format!("· {}（{}{used}）", safe(topic), interest_label(kind))
            })
            .collect(),
        picks: (all.iter())
            .map(|(topic, kind, ..)| (tag(topic), format!("{topic}（{}）", interest_label(kind))))
            .collect(),
        hint: "选一个来删掉",
        empty: "还没有。打开冒泡以后，这里聊上几句、停下来一阵，它会把看出来的大家感兴趣的话题记在这里，冒泡时拿去搜。也可以自己加。",
        buttons: vec![at.button("int-add", "添加", Style::Plain)],
    };
    Ok(list.view(at, page, notice))
}

pub(super) fn interest(
    at: &At<'_>,
    ctx: &Context<'_>,
    mark: &str,
    page: usize,
) -> Result<Option<Vec<Value>>> {
    let all = ctx.db.interests(at.cid as i64)?;
    let found = all.into_iter().find(|(topic, ..)| tag(topic) == mark);
    Ok(found.map(|(topic, kind, ..)| {
        let (about, act) = match kind.as_str() {
            "auto" => (
                "这是它自己从聊天里看出来的。只删掉的话，下次冒泡它多半又会挑这个，所以会记成“不让搜”。",
                "以后别搜这个",
            ),
            "blocked" => ("现在不让它搜这个。", "可以搜了"),
            _ => ("管理员加的。", "删掉"),
        };
        opened(
            at,
            &format!("兴趣 · {}", safe(&topic)),
            about.into(),
            &format!("int:{page}"),
            at.button(&format!("int-del:{mark}:{page}"), act, Style::Danger),
        )
    }))
}

pub(super) fn reminders(
    at: &At<'_>,
    ctx: &Context<'_>,
    page: usize,
    notice: &str,
) -> Result<Vec<Value>> {
    let all = ctx.db.guild_reminders(at.gid as i64)?;
    let list = List {
        verb: "rem",
        title: format!(
            "这个服务器的提醒 · {} / {} 条",
            all.len(),
            ctx.cfg.engine.remind_max_per_server
        ),
        about: vec!["到点在频道里说的都在这里，私信里的不列。".into()],
        lines: all.iter().map(|r| reminder_line(r, ctx)).collect(),
        picks: (all.iter())
            .map(|r| {
                let when = when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone);
                let name = format!("({}) {when} 提醒{}：{}", r.id, whom_text(r, None), r.text);
                (r.id.to_string(), name)
            })
            .collect(),
        hint: "选一条来取消",
        empty: "现在没有。群友叫它时说“明天九点提醒我……”就能设。不想让这里设提醒，就在「要改哪一项」里把「提醒」关掉。",
        buttons: Vec::new(),
    };
    Ok(list.view(at, page, notice))
}

pub(super) fn reminder(
    at: &At<'_>,
    ctx: &Context<'_>,
    no: i64,
    page: usize,
) -> Result<Option<Vec<Value>>> {
    let all = ctx.db.guild_reminders(at.gid as i64)?;
    Ok(all.iter().find(|r| r.id == no).map(|r| {
        opened(
            at,
            "取消这条提醒？",
            reminder_line(r, ctx),
            &format!("rem:{page}"),
            at.button(&format!("rem-del:{no}:{page}"), "取消提醒", Style::Danger),
        )
    }))
}

/// 本服务器的一页 25 张，正好放进一个选单；通用的一页 50 张，只列名字。
const OWN: usize = ui::OPTIONS;
const SHARED: usize = 50;

/// 表情包那一页。后台存完图、删完图也用它更新面板，所以不碰引擎。
pub(super) fn memes(
    prefix: &str,
    cfg: &AppConfig,
    guild: u64,
    quiet: bool,
    page: usize,
    notice: &str,
) -> Vec<Value> {
    let (shared, own): (Vec<_>, Vec<_>) = (super::library(cfg).entries(guild).into_values())
        .map(|m| (m.shared, m.name))
        .partition(|m| m.0);
    let pages = own
        .len()
        .div_ceil(OWN)
        .max(shared.len().div_ceil(SHARED))
        .max(1);
    let page = page.min(pages - 1);
    let names = |all: &[(bool, String)], size: usize| {
        let part: Vec<_> = (all.iter().skip(page * size).take(size))
            .map(|(_, name)| safe(name))
            .collect();
        match (all.len(), part.len()) {
            (0, _) => "还没有".into(),
            (n, 0) => format!("{n} 张，都在前面几页"),
            (n, _) => format!("{n} 张\n{}", part.join("、")),
        }
    };
    let mut lines = Vec::new();
    if quiet {
        lines.push("⚠️ 这里关掉了发图，它不会发：在「要改哪一项」里把「发图」打开。".into());
    }
    lines.push(format!("**这个服务器的**：{}", names(&own, OWN)));
    lines.push(format!(
        "**通用的**：{}\n-# 通用的由 bot 主人在 NAS 上的 {}/ 里加、删",
        names(&shared, SHARED),
        discord_safe(&cfg.bot.meme_dir)
    ));
    let mut blocks = vec![
        head("表情包", notice, "它按名字挑图，名字写清楚是什么意思最好"),
        numbered(&lines.join("\n"), page, pages),
    ];
    let options: Vec<_> = (own.iter().skip(page * OWN).take(OWN))
        .map(|(_, name)| ui::option(tag(name), name, ""))
        .collect();
    if !options.is_empty() {
        let id = format!("{prefix}img-pick:{page}");
        blocks.push(ui::select(id, "选一张来删掉", options));
    }
    let button = |what: &str, name| ui::button(format!("{prefix}{what}"), name, Style::Plain);
    let mut buttons = vec![button("home", "‹ 返回")];
    buttons.extend(turn(prefix, "img", page, pages));
    buttons.push(button("img-add", "上传一张"));
    blocks.push(ui::row(buttons));
    blocks
}

/// 指纹对得上的那张，只找这个服务器自己的。
pub(super) fn own_meme(cfg: &AppConfig, guild: u64, mark: &str) -> Option<String> {
    (super::library(cfg).entries(guild).into_values())
        .filter(|m| !m.shared)
        .map(|m| m.name)
        .find(|name| tag(name) == mark)
}

pub(super) fn meme(at: &At<'_>, cfg: &AppConfig, mark: &str, page: usize) -> Option<Vec<Value>> {
    own_meme(cfg, at.gid, mark).map(|name| {
        opened(
            at,
            &format!("表情包 · {}", safe(&name)),
            "删掉以后找不回来，想再用要重新上传。".into(),
            &format!("img:{page}"),
            at.button(&format!("img-del:{mark}:{page}"), "删掉这张", Style::Danger),
        )
    })
}

pub(super) fn add_meme(at: &At<'_>, cfg: &AppConfig) -> Value {
    let size = cfg.engine.image_max_bytes / 1_000_000;
    let file = json!({"type":19,"custom_id":"image","min_values":1,"max_values":1,"required":true,
        "file_types":[".png",".jpg",".jpeg",".gif",".webp"]});
    ui::form(
        at.id("img-new"),
        "上传表情包",
        vec![
            ui::field(
                "图片",
                &format!("PNG、JPG、GIF、WebP，{size} MB 以内"),
                file,
            ),
            ui::field(
                "名字",
                "写清楚是什么意思，比如“熊猫头-无语”，它按名字挑图。不填就用文件名",
                ui::input("name", "", 40, false),
            ),
        ],
    )
}
