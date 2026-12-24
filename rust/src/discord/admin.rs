//! 服务器管理命令。只有当前服的管理员能执行，按钮与弹窗提交时重新检查权限和目标。
use super::{
    commands::{Context, Interaction, choices, manages, modal, reply},
    delivery::reminder_response,
    id, incoming, naming,
};
use crate::{
    config::{self, Kind, Level, PRESETS, RESET_WORDS, format_value},
    engine::{
        Engine, persona,
        reminders::{when_text, where_text, whom_text},
    },
    files::{MemeLibrary, Parser},
    net::HttpClient,
    prompts::PERSONA_MAX_CHARS,
    settings::{Context as Room, Scope},
    store::{
        Store,
        memories::{Memory, clean_memory},
        preferences::PersonaChange,
        reminders::{Reminder, ReminderScope},
    },
    textutil::{discord_safe, one_line, split_for_discord},
    voice::Place,
};
use rusqlite::Result;
use serde_json::{Value, json};
use std::collections::HashMap;

mod lists;
mod status;
pub(super) mod upload;

pub struct AdminInput<'a> {
    pub event: &'a Value,
    pub guild: &'a Value,
    pub http: &'a HttpClient,
    pub parser: &'a Parser,
}

#[derive(Default)]
pub struct Admin {
    pending: HashMap<String, Pending>,
}

struct Pending {
    user: u64,
    channel: u64,
    guild: u64,
    expires: f64,
    action: Action,
}

enum Action {
    Persona(Scope, String),
    Clear(MemoryScope),
    Page(List, usize),
}

#[derive(PartialEq)]
struct MemoryScope {
    scope: i64,
    members: Vec<i64>,
    epoch: u64,
}

impl MemoryScope {
    fn load(db: &Store, guild: i64) -> Result<Self> {
        let scope = db.memory_scope(guild)?;
        let members = match db.group_of(guild)? {
            Some(group) => db.group_members(group)?,
            None => vec![],
        };
        Ok(Self {
            scope,
            members,
            epoch: db.group_epoch(guild),
        })
    }
}

#[derive(Clone, Copy)]
enum List {
    Area,
    Memories,
    Reminders,
    Interests,
    Memes,
}

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn room(i: &Interaction, input: &AdminInput<'_>) -> Room {
    let info = rows(&input.guild["channels"])
        .chain(rows(&input.guild["threads"]))
        .chain([&input.event["channel"]])
        .find(|c| id(&c["id"]) == Some(i.channel))
        .and_then(|c| incoming::place(input.guild, c));
    Room {
        guild_id: i.guild,
        channel_id: Some(i.channel),
        parent_id: info.as_ref().and_then(|c| c.parent_id),
        category_id: info.and_then(|c| c.category_id),
    }
}

fn scope(i: &Interaction, room: Room, key: &str) -> Option<Scope> {
    let target = match key {
        "dm" | "dm_memory" | "cross_server" => "guild",
        "bubble" => "channel",
        _ => {
            i.options["范围"]
                .as_str()
                .unwrap_or(if key == "persona" { "guild" } else { "channel" })
        }
    };
    match target {
        "category" => room.category_id.map(Scope::Category),
        "guild" => i.guild.map(Scope::Guild),
        "channel" => Some(Scope::Channel(i.channel)),
        _ => None,
    }
}

fn label(scope: Scope) -> &'static str {
    match scope {
        Scope::Guild(_) => "全服务器",
        Scope::Channel(_) => "本频道",
        Scope::Category(_) => "本类别",
        Scope::Global => "全局",
    }
}

fn show(e: &Engine<'_>, room: Room, key: &str) -> String {
    match (config::spec(key), e.settings.get(key, room)) {
        (Some(spec), Some(v)) => format_value(spec, v),
        _ => "未设置".into(),
    }
}

fn configure(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>, room: Room) -> Result<Value> {
    let (key, raw) = match i.path.as_str() {
        "区域 允许" => ("enabled", json!(true)),
        "区域 禁止" => ("enabled", json!(false)),
        "区域 跟随上级" => ("enabled", Value::Null),
        "设置" => {
            let key = i.options["参数"].as_str().unwrap_or("");
            if matches!(key, "enabled" | "persona")
                || config::spec(key).is_none_or(|s| s.level != Level::Admin)
            {
                return Ok(reply("这个参数不能通过此命令修改。"));
            }
            let value = i.options["值"].as_str().unwrap_or("").trim();
            (
                key,
                if RESET_WORDS.contains(&value) {
                    Value::Null
                } else {
                    json!(value)
                },
            )
        }
        "档位" => ("preset", Value::Null),
        _ => return Ok(reply("未知设置。")),
    };
    let Some(target) = scope(i, room, key) else {
        return Ok(reply("这个频道没有类别，请选本频道或全服务器。"));
    };
    let where_ = label(target);
    if key == "preset" {
        let Some(&(name, minutes, follow)) = PRESETS.iter().find(|p| i.options["档位"] == p.0)
        else {
            return Ok(reply("没有这个档位。"));
        };
        for (key, v) in [("check_minutes", json!(minutes)), ("follow", json!(follow))] {
            if e.settings.set(target, key, &v).is_err() {
                return Ok(reply("保存档位失败，请检查当前设置。"));
            }
        }
        return Ok(reply(format!(
            "{where_}已切到「{name}」档。每 {minutes} 分钟左右看一次{}。",
            if follow { "，聊起来就跟着" } else { "" }
        )));
    }
    let spec = config::spec(key).unwrap();
    let saved = if raw.is_null() {
        e.settings.unset(target, key).map(|_| None)
    } else {
        if let Err(err) = config::parse_value(spec, &raw) {
            return Ok(reply(format!("没改成：{err}")));
        }
        e.settings.set(target, key, &raw).map(Some)
    };
    let Ok(saved) = saved else {
        return Ok(reply("保存设置失败。"));
    };
    e.refresh_privacy(ctx.now)?;
    let from = e.settings.source(key, room);
    let mut lines = Vec::new();
    if key == "enabled" {
        let done = match &saved {
            None => "跟随上级",
            Some(Value::Bool(true)) => "允许",
            Some(_) => "禁止",
        };
        lines.push(format!("{where_}：已设为「{done}」。"));
        let here = if status::on(e, room, key) {
            "会回应"
        } else {
            "不回应"
        };
        lines.push(format!("现在这个频道：{here}（来自{from}）"));
        if raw == false && matches!(target, Scope::Guild(_)) {
            lines.push("现在是白名单模式：在要用的频道里执行 `/dsadmin 区域 允许`（或选“本类别”放开整个区）。".into());
        }
    } else {
        if let Some(v) = &saved {
            lines.push(format!(
                "{where_}：「{}」= {}",
                spec.label,
                format_value(spec, v)
            ));
            lines.push(format!("（{}）", spec.help));
        } else {
            lines.push(format!("{where_}：「{}」已恢复默认。", spec.label));
        }
        // 刚在本频道设的、只看全服务器这一级的、下面会细说的，不用再写这个频道现在是什么。
        let plain = saved.is_some() && matches!(target, Scope::Channel(_))
            || matches!(
                key,
                "dm" | "dm_memory" | "cross_server" | "bubble" | "share_memory"
            );
        if !plain {
            let here = show(e, room, key);
            lines.push(format!("现在这个频道：{here}（来自{from}）"));
        }
    }
    let value = e.settings.overrides(target).get(key).cloned();
    lines.extend(status::notes(e, ctx, room, key, value.as_ref(), target)?);
    Ok(reply(lines.join("\n")))
}

fn save_persona(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    scope: Scope,
    inherited: &str,
) -> Result<Value> {
    let Some(text) = i.options["text"]
        .as_str()
        .map(str::trim)
        .filter(|s| s.chars().count() <= PERSONA_MAX_CHARS)
    else {
        return Ok(reply("没有收到有效的人设，未保存。"));
    };
    let old = e
        .settings
        .overrides(scope)
        .get("persona")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let new = (!text.is_empty() && text != inherited.trim()).then(|| text.to_string());
    let done = match (&new, scope) {
        (Some(_), _) => "人设已更新",
        (None, Scope::Guild(_)) => "已恢复默认人设",
        (None, _) => "已改为沿用上一级的人设",
    };
    if old != new {
        let saved = if let Some(value) = &new {
            e.settings.set(scope, "persona", &json!(value)).map(|_| ())
        } else {
            e.settings.unset(scope, "persona")
        };
        if saved.is_err() {
            return Ok(reply("保存人设失败。"));
        }
        ctx.db.add_persona_change(
            &PersonaChange {
                ts: ctx.now,
                scope,
                old,
                new,
                by_user: i.user as i64,
                via: "command".into(),
            },
            "",
        )?;
    }
    Ok(reply(format!(
        "{}：{done}，下一轮对话生效。\n改动比较大的话，可以用 `/dsadmin 清空记忆` 让它不受之前说话风格的影响。",
        label(scope)
    )))
}

/// 组里别的服务器记的写明是谁记的。
fn origin(m: &Memory, e: &Engine<'_>, guild: i64) -> Option<String> {
    (m.origin.filter(|&g| g != guild)).map(|g| naming::server(e, g))
}

fn memory_line(m: &Memory, e: &Engine<'_>, guild: i64) -> String {
    let origin = origin(m, e, guild).map_or_else(String::new, |s| format!("（{s}记的）"));
    format!("({}) {}{origin}", m.no, m.text)
}

fn reminder_line(r: &Reminder, ctx: &Context<'_>) -> String {
    format!(
        "({}) {} · {} · {} 设的 · 提醒{}：{}",
        r.id,
        when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone),
        where_text(r),
        naming::safe(&r.owner_name),
        discord_safe(&whom_text(r, None)),
        discord_safe(&r.text)
    )
}

fn interest_label(kind: &str) -> &'static str {
    match kind {
        "auto" => "它从聊天里看出来的",
        "blocked" => "不让搜的",
        _ => "管理员加的",
    }
}

fn memes(ctx: &Context<'_>) -> MemeLibrary {
    MemeLibrary::new(
        &ctx.cfg.bot.meme_dir,
        &ctx.cfg.bot.server_meme_dir,
        ctx.cfg.engine.image_max_bytes,
    )
}

fn autocomplete(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>, gid: i64) -> Result<Value> {
    let field = i.focus.as_deref().unwrap_or("");
    let value = &i.options[field];
    let query = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
        .trim()
        .to_lowercase();
    let mut items = Vec::new();
    let mut add = |name: String, value: Value| {
        if items.len() < 25 && name.to_lowercase().contains(&query) {
            items.push(json!({"name":name,"value":value}));
        }
    };
    match (i.path.as_str(), field) {
        ("设置", "值") => {
            let key = i.options["参数"].as_str().unwrap_or("");
            if let Some(spec) = config::SPECS
                .iter()
                .find(|s| s.level == Level::Admin && (s.key == key || s.label == key))
            {
                let options: &[&str] = match spec.kind {
                    Kind::Bool(_) => &["开", "关"],
                    Kind::Text(_, _) if key == "bubble" || key == "冒泡" => {
                        &["关", "低", "中", "高"]
                    }
                    Kind::Text(_, choices) => choices,
                    _ => &[],
                };
                for &v in options {
                    add(v.into(), json!(v));
                }
                add("默认（恢复成上一级的设置）".into(), json!("默认"));
            }
        }
        ("长期记忆 查看" | "长期记忆 删除", "编号") => {
            if let Some(m) = e.memory {
                for row in m.entries(ctx.db.memory_scope(gid)?)? {
                    add(memory_line(&row, e, gid), json!(row.no));
                }
            }
        }
        ("提醒 取消", "编号") => {
            for r in &ctx.db.guild_reminders(gid)? {
                let when = when_text(r.due_at, ctx.now, &ctx.cfg.bot.timezone);
                let label = format!("({}) {when} 提醒{}：{}", r.id, whom_text(r, None), r.text);
                add(label, json!(r.id));
            }
        }
        ("兴趣 删除", "话题") => {
            for (topic, kind, _, _) in ctx.db.interests(i.channel as i64)? {
                add(
                    format!("{topic}（{}）", interest_label(&kind)),
                    json!(topic),
                );
            }
        }
        ("表情包 删除", "名字") => {
            for m in memes(ctx)
                .entries(gid as u64)
                .into_values()
                .filter(|m| !m.shared)
            {
                add(m.name.clone(), json!(m.name));
            }
        }
        _ => {}
    }
    Ok(choices(items))
}

fn listing(
    list: List,
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    input: &AdminInput<'_>,
) -> Result<String> {
    let gid = i.guild.unwrap() as i64;
    Ok(match (list, e.memory) {
        (List::Area, _) => lists::areas(e, input.guild, room(i, input)),
        (List::Memories, Some(memory)) => lists::memories(e, ctx, memory, gid)?,
        (List::Memories, None) => "长期记忆没有启用。".into(),
        (List::Reminders, _) => lists::reminders(ctx, gid)?,
        (List::Interests, _) => format!(
            "**这个频道的兴趣**\n{}",
            status::interests(e, ctx, i.channel)?.join("\n")
        ),
        (List::Memes, _) => lists::memes(e, ctx, gid as u64),
    })
}

fn interest(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>, room: Room) -> Result<Value> {
    let name = clean_memory(i.options["话题"].as_str().unwrap_or(""))
        .chars()
        .take(40)
        .collect::<String>();
    let name = name.trim();
    if name.is_empty() {
        return Ok(reply("请填写话题。"));
    }
    let cid = i.channel as i64;
    let shown = discord_safe(name);
    if i.path == "兴趣 添加" {
        ctx.db.set_interest(cid, name, "manual", ctx.now)?;
        let mut text = format!("已加上：「{shown}」。");
        if show(e, room, "bubble") == "关" {
            text.push_str("\n⚠️ 这个频道没开冒泡，现在用不上：`/dsadmin 设置 参数:冒泡 值:中` 打开（低 / 中 / 高）");
        }
        return Ok(reply(text));
    }
    let entry = ctx.db.interests(cid)?.into_iter().find(|r| r.0 == name);
    Ok(reply(match entry.as_ref().map(|r| r.1.as_str()) {
        // 它自己从聊天里看出来的：光删掉的话下次冒泡多半又会挑它，所以记成不让搜。
        Some("auto") => {
            ctx.db.set_interest(cid, name, "blocked", ctx.now)?;
            format!("已删掉「{shown}」，以后它也不会再搜这个（想让它搜就再“添加”一次）。")
        }
        Some(kind) => {
            ctx.db.delete_interest(cid, name)?;
            if kind == "blocked" {
                format!("已经可以搜了：从“不让搜”里拿掉了「{shown}」。")
            } else {
                format!("已删掉「{shown}」。")
            }
        }
        None => format!("这个频道没记着「{shown}」（`/dsadmin 兴趣 查看` 能看到全部）。"),
    }))
}

fn bits(v: &Value) -> Option<u64> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| v.as_u64())
}

const ADMIN: u64 = 1 << 3;
const VIEW_CHANNEL: u64 = 1 << 10;

fn bot_roles(guild: &Value, bot: u64) -> Option<&[Value]> {
    let member = rows(&guild["members"]).find(|m| id(&m["user"]["id"]) == Some(bot))?;
    member["roles"].as_array().map(Vec::as_slice)
}

// 管理员不受频道覆盖影响。其余先合并全服覆盖，再依次应用所有角色及成员本人覆盖。
fn effective_permissions(guild: &Value, channel: &Value, bot: u64, roles: &[u64]) -> Option<u64> {
    let gid = id(&guild["id"])?;
    let mut base = 0;
    for rid in std::iter::once(&gid).chain(roles.iter()) {
        let role = rows(&guild["roles"]).find(|r| id(&r["id"]) == Some(*rid))?;
        base |= bits(&role["permissions"])?;
    }
    if base & ADMIN != 0 {
        return Some(u64::MAX);
    }
    let mut masks = [(0, 0); 3];
    for rule in channel["permission_overwrites"].as_array()? {
        let rid = id(&rule["id"])?;
        let index = match bits(&rule["type"])? {
            0 if rid == gid => 0,
            0 if roles.contains(&rid) => 1,
            1 if rid == bot => 2,
            _ => continue,
        };
        masks[index].0 |= bits(&rule["deny"])?;
        masks[index].1 |= bits(&rule["allow"])?;
    }
    for (deny, allow) in masks {
        base = (base & !deny) | allow;
    }
    Some(base)
}

fn has_permissions(
    guild: &Value,
    channel: &Value,
    bot: u64,
    roles: &[u64],
    required: u64,
) -> Option<bool> {
    effective_permissions(guild, channel, bot, roles).map(|mask| mask & required == required)
}

// 频道链接没有交互自带的 app_permissions。任何缺失的角色都有可能携带拒绝覆盖。
pub(super) fn can_view(guild: &Value, channel: &Value, bot: u64) -> bool {
    if guild["unavailable"] == true
        || (!channel["guild_id"].is_null() && id(&channel["guild_id"]) != id(&guild["id"]))
    {
        return false;
    }
    let Some(roles) =
        bot_roles(guild, bot).and_then(|ids| ids.iter().map(id).collect::<Option<Vec<_>>>())
    else {
        return false;
    };
    has_permissions(guild, channel, bot, &roles, VIEW_CHANNEL) == Some(true)
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum TextAccess {
    Hidden,
    ReadOnly,
    ReadWrite,
}

/// 网关快照只保留 bot 自己的成员资料。角色信息不全时不能推断它看不到频道。
pub(super) fn text_access(guild: &Value, channel: &Value) -> Option<TextAccess> {
    let [me] = guild["members"].as_array()?.as_slice() else {
        return None;
    };
    let roles: Option<Vec<_>> = me["roles"].as_array()?.iter().map(id).collect();
    let bot = id(&me["user"]["id"])?;
    let mask = effective_permissions(guild, channel, bot, &roles?)?;
    Some(if mask & VIEW_CHANNEL == 0 {
        TextAccess::Hidden
    } else if mask & (1 << 11) == 0 {
        TextAccess::ReadOnly
    } else {
        TextAccess::ReadWrite
    })
}

/// 每个语音频道的名字，以及 bot 进不去、放不出声音的原因。
pub(super) fn voice_places(guild: &Value, bot: u64) -> Vec<Place> {
    const CONNECT: u64 = 1 << 20;
    const SPEAK: u64 = 1 << 21;
    const MOVE_MEMBERS: u64 = 1 << 24;
    let roles: Option<Vec<_>> = bot_roles(guild, bot).and_then(|ids| ids.iter().map(id).collect());
    rows(&guild["channels"])
        .filter(|c| matches!(c["type"].as_u64(), Some(2 | 13)))
        .filter_map(|c| {
            let name = one_line(c["name"].as_str().unwrap_or("语音频道"), 60);
            // 资料不全时先试着进，进不去再说。
            let may = |bits| {
                roles
                    .as_ref()
                    .and_then(|roles| has_permissions(guild, c, bot, roles, bits))
                    .unwrap_or(true)
            };
            let problem = if c["type"] == 13 {
                Some(format!(
                    "「{name}」是舞台频道，那里放不了歌，换个普通的语音频道"
                ))
            } else if !may(VIEW_CHANNEL | CONNECT) {
                Some(format!("我没有进「{name}」的权限（要给 bot「连接」权限）"))
            } else if !may(SPEAK) {
                Some(format!("我在「{name}」里没有「说话」权限，放不出声音"))
            } else {
                None
            };
            let limit = c["user_limit"].as_u64().unwrap_or(0) as usize;
            Some(Place {
                id: id(&c["id"])?,
                name,
                problem,
                limit: if may(MOVE_MEMBERS) { 0 } else { limit },
            })
        })
        .collect()
}

fn can_send(input: &AdminInput<'_>, channel: &Value, here: bool) -> Option<bool> {
    const REQUIRED: u64 = VIEW_CHANNEL | (1 << 11);
    if here && let Some(mask) = bits(&input.event["app_permissions"]) {
        return Some(mask & ADMIN != 0 || mask & REQUIRED == REQUIRED);
    }
    let bot = id(&input.event["application_id"])?;
    let roles: Vec<_> = bot_roles(input.guild, bot)?.iter().filter_map(id).collect();
    has_permissions(input.guild, channel, bot, &roles, REQUIRED)
}

fn announce(i: &Interaction, ctx: &Context<'_>, input: &AdminInput<'_>, gid: i64) -> Result<Value> {
    if i.path == "公告频道 取消" {
        let had = ctx.db.announce_channel(gid)?.is_some();
        ctx.db.set_announce_channel(gid, None)?;
        return Ok(reply(if had {
            "好了：这个服务器不再收更新公告。"
        } else {
            "这个服务器本来就没设公告频道，不收更新公告。"
        }));
    }
    let target = id(&i.options["频道"]).unwrap_or(i.channel);
    let Some(ch) = rows(&input.guild["channels"]).find(|c| {
        id(&c["id"]) == Some(target)
            && matches!(c["type"].as_u64(), Some(0 | 5))
            && (c["guild_id"].is_null() || id(&c["guild_id"]) == i.guild)
    }) else {
        return Ok(reply("请选择本服务器的文字或公告频道。"));
    };
    match can_send(input, ch, target == i.channel) {
        Some(true) => {}
        Some(false) => {
            return Ok(reply(format!(
                "它在 <#{target}> 没有发言权限：先给它权限，或者换一个频道。"
            )));
        }
        None => {
            return Ok(reply(
                "无法确认发言权限。请到目标频道直接运行 /dsadmin 公告频道 设为。",
            ));
        }
    }
    ctx.db.set_announce_channel(gid, Some(target as i64))?;
    Ok(reply(format!(
        "好了：bot 主人发更新公告时，会发到 <#{target}>（说的是 bot 有什么新功能、改了什么；不会 @ 任何人）。不想收了用 `/dsadmin 公告频道 取消`。"
    )))
}

pub(super) fn authorized(i: &Interaction, event: &Value, guild: &Value) -> Option<u64> {
    i.guild.filter(|&g| {
        id(&guild["id"]) == Some(g)
            && id(&event["guild_id"]) == Some(g)
            && id(&event["member"]["user"]["id"]) == Some(i.user)
            && id(&event["channel_id"]).or_else(|| id(&event["channel"]["id"])) == Some(i.channel)
            && rows(&guild["channels"])
                .chain(rows(&guild["threads"]))
                .any(|ch| {
                    id(&ch["id"]) == Some(i.channel)
                        && (ch["guild_id"].is_null() || id(&ch["guild_id"]) == Some(g))
                })
            && manages(event)
    })
}

impl Admin {
    fn reserve(&mut self, i: &Interaction, now: f64, action: Action) -> String {
        let (kind, ttl) = match action {
            Action::Persona(..) => ("persona", 900.),
            Action::Clear(_) => ("clear", 60.),
            Action::Page(..) => ("page", 300.),
        };
        let key = format!("p8admin:{kind}:{}", i.id);
        self.pending.insert(
            key.clone(),
            Pending {
                user: i.user,
                channel: i.channel,
                guild: i.guild.unwrap(),
                expires: now + ttl,
                action,
            },
        );
        key
    }

    fn page(
        &mut self,
        i: &Interaction,
        e: &Engine<'_>,
        ctx: &Context<'_>,
        input: &AdminInput<'_>,
        list: List,
        index: usize,
    ) -> Result<Value> {
        // 重新查询，避免翻页时重复披露已撤回的内容。
        let pages = split_for_discord(&listing(list, i, e, ctx, input)?, 1850);
        let index = index.min(pages.len().saturating_sub(1));
        let mut text = pages.get(index).cloned().unwrap_or_default();
        if pages.len() > 1 {
            text.push_str(&format!("\n第 {} / {} 页", index + 1, pages.len()));
        }
        let mut response = reminder_response(&text, i.kind == 3);
        if pages.len() > 1 {
            let next = (index + 1) % pages.len();
            let key = self.reserve(i, ctx.now, Action::Page(list, next));
            response["data"]["components"] = json!([{"type":1,"components":[{"type":2,"style":2,"custom_id":key,"label":if next==0{"回到首页"}else{"下一页"}}]}]);
        }
        Ok(response)
    }

    fn submit(
        &mut self,
        i: &Interaction,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        input: &AdminInput<'_>,
    ) -> Result<Value> {
        let Some(p) = self.pending.get(&i.custom_id) else {
            return Ok(reply("操作已过期，请重新使用命令。"));
        };
        if p.user != i.user || Some(p.guild) != i.guild || p.channel != i.channel {
            return Ok(reply("只有发起者能在原频道操作。"));
        }
        if !matches!(
            (&p.action, i.kind),
            (Action::Persona(..), 5) | (Action::Clear(_) | Action::Page(..), 3)
        ) {
            return Ok(reply("操作类型不匹配。"));
        }
        let Pending { action, guild, .. } = self.pending.remove(&i.custom_id).unwrap();
        match action {
            Action::Persona(target, base) => {
                if let Scope::Category(cid) = target
                    && room(i, input).category_id != Some(cid)
                {
                    return Ok(reply("频道所在类别已更改，请重新打开人设。"));
                }
                save_persona(i, e, ctx, target, &base)
            }
            Action::Clear(before) => {
                if before != MemoryScope::load(ctx.db, guild as i64)? {
                    return Ok(reminder_response(
                        "服务器组刚变过，未清空长期记忆。请重新确认。",
                        true,
                    ));
                }
                let Some(mem) = e.memory else {
                    return Ok(reply("长期记忆没有启用。"));
                };
                let count = mem.clear(before.scope)?;
                Ok(reminder_response(
                    &format!("已清空长期记忆（{count} 条）。"),
                    true,
                ))
            }
            Action::Page(list, index) => self.page(i, e, ctx, input, list, index),
        }
    }

    fn memory(
        &mut self,
        i: &Interaction,
        e: &Engine<'_>,
        ctx: &Context<'_>,
        gid: i64,
    ) -> Result<Value> {
        let Some(mem) = e.memory else {
            return Ok(reply("长期记忆没有启用。"));
        };
        let scope = ctx.db.memory_scope(gid)?;
        let count = mem.count(scope)?;
        let cfg = &ctx.cfg.engine;
        match i.path.as_str() {
            "长期记忆 添加" => {
                let entry = clean_memory(i.options["内容"].as_str().unwrap_or(""));
                if entry.is_empty() || entry.chars().count() > cfg.memory_entry_chars {
                    return Ok(reply(format!(
                        "请填写内容，每条最多 {} 字。",
                        cfg.memory_entry_chars
                    )));
                }
                if count >= cfg.memory_max_entries {
                    let max = cfg.memory_max_entries;
                    return Ok(reply(format!(
                        "已经记满了（现在 {count} 条，最多 {max} 条）：先删掉 {} 条才能再记。",
                        count - max + 1
                    )));
                }
                let no = mem.add(scope, &entry, "command", ctx.now, Some(gid))?;
                Ok(reply(format!("已记下第 {no} 条：{entry}")))
            }
            "长期记忆 清空" => {
                if count == 0 {
                    return Ok(reply("目前没有长期记忆。"));
                }
                let where_ = if scope == gid {
                    "本服务器"
                } else {
                    "整个服务器组共享"
                };
                let key = self.reserve(i, ctx.now, Action::Clear(MemoryScope::load(ctx.db, gid)?));
                let mut r = reply(format!(
                    "确定要清空{where_}的全部 {count} 条长期记忆吗？无法撤销，请在 60 秒内确认。"
                ));
                r["data"]["components"] = json!([{"type":1,"components":[{"type":2,"style":4,"custom_id":key,"label":"确认清空"}]}]);
                Ok(r)
            }
            _ => {
                let no = i.options["编号"].as_i64().unwrap_or(0);
                let Some(m) = mem.get(scope, no)? else {
                    return Ok(reply(format!(
                        "没有第 {no} 条（`/dsadmin 长期记忆 查看` 能看到编号）。"
                    )));
                };
                if i.path == "长期记忆 删除" && mem.delete(scope, no)? {
                    let whose = origin(&m, e, gid)
                        .map_or_else(String::new, |s| format!("（这条是{s}记的）"));
                    return Ok(reply(format!("已删掉第 {no} 条：{}{whose}", m.text)));
                }
                Ok(reply(memory_line(&m, e, gid)))
            }
        }
    }

    pub async fn handle(
        &mut self,
        i: &Interaction,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        input: AdminInput<'_>,
    ) -> Result<Value> {
        self.pending.retain(|_, p| p.expires > ctx.now);
        let Some(gid) = authorized(i, input.event, input.guild) else {
            return Ok(if i.kind == 4 {
                choices(vec![])
            } else {
                reply("需要本服务器的管理服务器权限。")
            });
        };
        let guild = gid as i64;
        if matches!(i.kind, 3 | 5) {
            return self.submit(i, e, ctx, &input);
        }
        if i.command != "dsadmin" {
            return Ok(reply("未知管理命令。"));
        }
        if i.kind == 4 {
            return autocomplete(i, e, ctx, guild);
        }
        if i.kind != 2 {
            return Ok(reply("无效交互。"));
        }
        let place = room(i, &input);
        let list = match i.path.as_str() {
            "区域 查看" => List::Area,
            "长期记忆 查看" if i.options["编号"].is_null() => List::Memories,
            "兴趣 查看" => List::Interests,
            "提醒 查看" => List::Reminders,
            "表情包 查看" => List::Memes,
            "状态" => return status::panel(i, e, ctx, place),
            "设置" | "档位" | "区域 允许" | "区域 禁止" | "区域 跟随上级" => {
                return configure(i, e, ctx, place);
            }
            "人设" => {
                let Some(scope) = scope(i, place, "persona") else {
                    return Ok(reply("这里没有类别，请选别的范围。"));
                };
                let base = persona::inherited(&e.settings, place, scope);
                let current = e.settings.overrides(scope);
                let text = current
                    .get("persona")
                    .and_then(Value::as_str)
                    .unwrap_or(&base);
                let key = self.reserve(i, ctx.now, Action::Persona(scope, base.clone()));
                let mut form = modal(&key, "修改人设", "人设", text, PERSONA_MAX_CHARS);
                form["data"]["components"][0]["description"] =
                    "写它是谁、什么性格、和群友是什么关系。清空就是默认人设，本类别、本频道的清空就是沿用上一级。".into();
                return Ok(form);
            }
            "长期记忆 查看" | "长期记忆 添加" | "长期记忆 删除" | "长期记忆 清空" =>
            {
                return self.memory(i, e, ctx, guild);
            }
            "兴趣 添加" | "兴趣 删除" => return interest(i, e, ctx, place),
            "提醒 取消" => {
                let no = i.options["编号"].as_i64().unwrap_or(0);
                return Ok(
                    match e
                        .reminders
                        .cancel(no, ReminderScope::Guild(guild), ctx.now)?
                    {
                        Some(r) => reply(format!("已取消：{}", reminder_line(&r, ctx))),
                        None => reply(
                            "没有这一条（从“编号”一栏列出来的里面选；已经到点、已经取消的不在里面）。",
                        ),
                    },
                );
            }
            "公告频道 设为" | "公告频道 取消" => {
                return announce(i, ctx, &input, guild);
            }
            "表情包 上传" | "表情包 删除" => {
                let edit = match upload::Edit::parse(i, input.event, ctx.cfg.engine.image_max_bytes)
                {
                    Ok(edit) => edit,
                    Err(response) => return Ok(response),
                };
                let prepared = match edit.prepare(input.http, input.parser).await {
                    Ok(prepared) => prepared,
                    Err(response) => return Ok(response),
                };
                let quiet = !status::on(e, place, "images");
                return Ok(prepared.save(gid, ctx.cfg, quiet, || true).await);
            }
            "清空记忆" => {
                let linked = ctx.db.sync_of(i.channel as i64)?.is_some();
                let past = !ctx.db.origin_syncs(i.channel as i64)?.is_empty();
                e.reset_channel(i.channel)?;
                return Ok(reply(if linked {
                    "已清空本频道的记录和共用摘要。其他频道的消息保留，之后照样连通。"
                } else if past {
                    "已清空本频道的对话和摘要，以前连通时留下的本频道记录也已删除。"
                } else {
                    "已清空本频道的对话记录和摘要。"
                }));
            }
            _ => return Ok(reply("未知管理命令。")),
        };
        self.page(i, e, ctx, &input, list, 0)
    }
}

#[cfg(test)]
mod channel_permissions {
    use super::*;

    fn guild() -> Value {
        json!({"id":"1", "members":[{"user":{"id":"33"},"roles":["17","18"]}],
            "roles":[{"id":"1","permissions":"1024"},{"id":"17","permissions":"0"},
                     {"id":"18","permissions":"0"}]})
    }

    #[test]
    fn viewing_needs_no_send_permission_and_honors_member_overrides_last() {
        let mut guild = guild();
        let mut ch = json!({"guild_id":"1","permission_overwrites":[]});
        assert!(can_view(&guild, &ch, 33));
        assert_eq!(
            has_permissions(&guild, &ch, 33, &[17, 18], 3072),
            Some(false)
        );
        ch["permission_overwrites"] = json!([
            {"type":0,"id":"17","allow":"0","deny":"1024"}
        ]);
        assert!(!can_view(&guild, &ch, 33));
        ch["permission_overwrites"] = json!([
            {"type":0,"id":"18","allow":"1024","deny":"0"},
            {"type":0,"id":"17","allow":"0","deny":"1024"},
            {"type":0,"id":"1","allow":"0","deny":"1024"}
        ]);
        assert!(can_view(&guild, &ch, 33));
        ch["permission_overwrites"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":1,"id":"33","allow":"0","deny":"1024"}));
        assert!(!can_view(&guild, &ch, 33));
        guild["roles"][1]["permissions"] = "8".into();
        assert!(can_view(&guild, &ch, 33));
    }

    #[test]
    fn incomplete_or_foreign_snapshots_do_not_grant_view_permission() {
        let mut guild = guild();
        let ch = json!({"guild_id":"1","permission_overwrites":[]});
        assert!(!can_view(&guild, &ch, 44));
        assert!(!can_view(
            &guild,
            &json!({"guild_id":"2","permission_overwrites":[]}),
            33
        ));
        assert!(!can_view(&guild, &json!({}), 33));
        for roles in [Value::Null, json!(["17", null]), json!(["17", "404"])] {
            guild["members"][0]["roles"] = roles;
            assert!(!can_view(&guild, &ch, 33));
        }
        guild["members"][0]["roles"] = json!([]);
        assert!(can_view(&guild, &ch, 33));
        guild["roles"][0]["permissions"] = Value::Null;
        assert!(!can_view(&guild, &ch, 33));
    }
}
