//! 服务器管理面板。只有当前服的管理员能用，每次点按钮、交弹窗都重新检查权限和目标。
use super::{
    commands::{Context, Interaction, manages, reply},
    id, incoming, naming,
    pages::{self, Click, tag},
    ui::{self, Tone},
};
use crate::{
    config::{self, AppConfig, Kind, Level, PRESETS, RESET_WORDS, Spec, format_value},
    engine::{
        Engine, persona,
        reminders::{when_text, where_text, whom_text},
    },
    files::MemeLibrary,
    prompts::PERSONA_MAX_CHARS,
    settings::{Context as Room, Scope},
    store::{
        Store,
        memories::{Memory, clean_memory},
        preferences::PersonaChange,
        reminders::{Reminder, ReminderScope},
    },
    textutil::{discord_safe, one_line},
    voice::Place,
};
use panel::At;
use rusqlite::Result;
use serde_json::{Value, json};
use std::collections::HashMap;

mod lists;
mod panel;
mod status;
pub(super) mod upload;

pub struct AdminInput<'a> {
    pub event: &'a Value,
    pub guild: &'a Value,
}

#[derive(Default)]
pub struct Admin {
    pending: HashMap<String, Pending>,
}

/// 等着再点一次“确认”的清空操作。只认发起的人、原来的频道，过时作废。
struct Pending {
    user: u64,
    channel: u64,
    guild: u64,
    expires: f64,
    action: Action,
}

const CONFIRM_SECONDS: f64 = 60.;

enum Action {
    Memories(MemoryScope),
    Chat,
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

const EXPIRED: &str = "这个按钮已经过期了，请重新输入 /dsadmin。";
const MOVED: &str = "⚠️ 没有改动：这个频道换了类别，请先重新选好改动的范围。";
const GONE: &str = "这一条已经不在了，或者刚刚变过，请重新选。";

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

fn admin_spec(key: &str) -> Option<&'static Spec> {
    config::spec(key).filter(|s| s.level == Level::Admin)
}

/// 改的是上一级，这个频道却有更具体的设置：不说的话会以为没生效。
fn still(at: &At<'_>, e: &Engine<'_>, key: &str, now: &str, here: &str) -> Option<String> {
    let owner = match e.settings.origin(key, at.room) {
        Some(Scope::Channel(id)) if id == at.cid => "它自己单独设过",
        Some(Scope::Channel(_)) => "它所在的频道单独设过",
        _ => "它所在的类别单独设过",
    };
    let here = discord_safe(here);
    (here != now).then(|| format!("不过 <#{}> 还是「{here}」，因为{owner}。", at.cid))
}

/// 改一项设置，返回写在面板上的话。raw 为空就是不单独设了。
fn change(
    at: &At<'_>,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    spec: &Spec,
    raw: Value,
) -> Result<String> {
    let (key, target) = (spec.key, at.target(spec.key));
    if !raw.is_null()
        && let Err(why) = config::parse_value(spec, &raw)
    {
        return Ok(format!("⚠️ 没改：{why}"));
    }
    let saved = if raw.is_null() {
        e.settings.unset(target, key)
    } else {
        e.settings.set(target, key, &raw).map(|_| ())
    };
    if saved.is_err() {
        return Ok("⚠️ 没存成，还是原来的设置。请稍后再试。".into());
    }
    e.refresh_privacy(ctx.now)?;
    let e = &*e;
    let now = discord_safe(&show(e, at.level(target), key));
    let how = if raw.is_null() {
        "不单独设了，现在是"
    } else {
        "改成了"
    };
    let mut lines = vec![format!(
        "✅ {}：「{}」{how}「{now}」",
        label(target),
        spec.label
    )];
    lines.extend(still(at, e, key, &now, &show(e, at.room, key)));
    let value = e.settings.overrides(target).get(key).cloned();
    let notes = status::notes(e, at.room, key, value.as_ref(), target);
    lines.extend(notes.into_iter().map(str::to_owned));
    Ok(lines.join("\n"))
}

/// 一键套用主动发言的节奏。
fn change_pace(at: &At<'_>, e: &mut Engine<'_>, index: usize) -> Option<String> {
    let &(name, minutes, follow) = PRESETS.get(index)?;
    for (key, value) in [("check_minutes", json!(minutes)), ("follow", json!(follow))] {
        if e.settings.set(at.scope, key, &value).is_err() {
            return Some("⚠️ 没存成，请看一下现在的节奏再试。".into());
        }
    }
    let mut text = format!("✅ {}：节奏改成了「{name}」", label(at.scope));
    if !status::on(e, at.level(at.scope), "proactive") {
        text.push_str("。主动发言还关着，打开以后才用得上");
    }
    let every = e.settings.get("check_minutes", at.room);
    let key = if every == Some(&json!(minutes)) {
        "follow"
    } else {
        "check_minutes"
    };
    if let Some(more) = still(at, e, key, name, status::preset(e, at.room)) {
        text = format!("{text}\n{more}");
    }
    Some(text)
}

/// base 是打开编辑框时上一级那份人设的指纹：原样交回来就还是沿用，不存成单独的一份。
fn save_persona(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    scope: Scope,
    base: &str,
) -> Result<String> {
    let Some(text) = i.options["text"]
        .as_str()
        .map(str::trim)
        .filter(|s| s.chars().count() <= PERSONA_MAX_CHARS)
    else {
        return Ok("⚠️ 没有收到有效的人设，没有保存。".into());
    };
    let old = e
        .settings
        .overrides(scope)
        .get("persona")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let new = (!text.is_empty() && tag(text) != base).then(|| text.to_string());
    let done = match (&new, scope) {
        (Some(_), _) => "人设已更新",
        (None, Scope::Guild(_)) => "用的是默认人设",
        (None, _) => "沿用上一级的人设",
    };
    if old != new {
        let saved = if let Some(value) = &new {
            e.settings.set(scope, "persona", &json!(value)).map(|_| ())
        } else {
            e.settings.unset(scope, "persona")
        };
        if saved.is_err() {
            return Ok("⚠️ 保存人设失败。".into());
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
    Ok(format!(
        "✅ {}：{done}，下一轮对话生效。\n改动比较大的话，可以回首页点「清空记忆」，让它不受之前说话风格的影响。",
        label(scope)
    ))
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

fn library(cfg: &AppConfig) -> MemeLibrary {
    MemeLibrary::new(
        &cfg.bot.meme_dir,
        &cfg.bot.server_meme_dir,
        cfg.engine.image_max_bytes,
    )
}

fn add_memory(at: &At<'_>, i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<String> {
    let (Some(memory), cfg) = (e.memory, &ctx.cfg.engine) else {
        return Ok("⚠️ 长期记忆没有启用。".into());
    };
    let gid = at.gid as i64;
    let scope = ctx.db.memory_scope(gid)?;
    let (count, max) = (memory.count(scope)?, cfg.memory_max_entries);
    let entry = clean_memory(i.options["text"].as_str().unwrap_or(""));
    if entry.is_empty() || entry.chars().count() > cfg.memory_entry_chars {
        return Ok(format!(
            "⚠️ 没记：要有内容，一条最多 {} 字。",
            cfg.memory_entry_chars
        ));
    }
    if count >= max {
        return Ok(format!(
            "⚠️ 没记：已经满了（现在 {count} 条，最多 {max} 条），先删掉 {} 条才能再记。",
            count - max + 1
        ));
    }
    let no = memory.add(scope, &entry, "command", ctx.now, Some(gid))?;
    Ok(format!("✅ 已记下第 {no} 条"))
}

/// 点开以后内容变过、或者整组换过，就不删：编号对应的已经是另一条了。
fn delete_memory(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    click: &Click<'_>,
) -> Result<String> {
    let scope = ctx.db.memory_scope(at.gid as i64)?;
    let no = click.arg(0).parse().unwrap_or(0);
    let found = match e.memory {
        Some(memory) => (memory.get(scope, no)?).filter(|m| tag(&m.text) == click.arg(1)),
        None => None,
    };
    Ok(match (e.memory, found) {
        (Some(memory), Some(m)) if memory.delete(scope, no)? => {
            format!("✅ 已删掉第 {no} 条：{}", one_line(&m.text, 60))
        }
        _ => GONE.into(),
    })
}

fn add_interest(at: &At<'_>, i: &Interaction, ctx: &Context<'_>) -> Result<String> {
    let name: String = clean_memory(i.options["text"].as_str().unwrap_or(""))
        .chars()
        .take(40)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        return Ok("⚠️ 没加：要写上话题。".into());
    }
    ctx.db
        .set_interest(at.cid as i64, name, "manual", ctx.now)?;
    Ok(format!("✅ 已加上「{}」", discord_safe(name)))
}

fn delete_interest(at: &At<'_>, ctx: &Context<'_>, mark: &str) -> Result<String> {
    let cid = at.cid as i64;
    let all = ctx.db.interests(cid)?;
    let Some((topic, kind, ..)) = all.into_iter().find(|(name, ..)| tag(name) == mark) else {
        return Ok(GONE.into());
    };
    let shown = discord_safe(&topic);
    // 它自己从聊天里看出来的：光删掉的话下次冒泡多半又会挑它，所以记成不让搜。
    if kind == "auto" {
        ctx.db.set_interest(cid, &topic, "blocked", ctx.now)?;
        return Ok(format!("✅ 以后不搜「{shown}」了"));
    }
    ctx.db.delete_interest(cid, &topic)?;
    Ok(if kind == "blocked" {
        format!("✅ 又可以搜「{shown}」了")
    } else {
        format!("✅ 已删掉「{shown}」")
    })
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

/// 公告要发到的频道。外层还要看这个频道在不在允许的范围里。
pub(super) fn announcing(i: &Interaction) -> Option<u64> {
    let (_, click) = panel::click(&i.custom_id)?;
    (click.verb == "news-set").then(|| id(&i.options["value"]))?
}

fn announce_to(
    at: &At<'_>,
    ctx: &Context<'_>,
    input: &AdminInput<'_>,
    target: Option<u64>,
) -> Result<String> {
    let Some((cid, channel)) =
        target.and_then(|cid| Some((cid, panel::text_channel(at.guild, cid)?)))
    else {
        return Ok("⚠️ 没改：要选本服务器的文字频道或公告频道。".into());
    };
    match can_send(input, channel, cid == at.cid) {
        Some(true) => {}
        Some(false) => {
            return Ok(format!(
                "⚠️ 没改：它在 <#{cid}> 没有发言权限。先给它权限，或者换一个频道。"
            ));
        }
        None => {
            return Ok(format!(
                "⚠️ 没改：看不出它在 <#{cid}> 能不能发言。请到那个频道里打开 /dsadmin，点「就发到这个频道」。"
            ));
        }
    }
    (ctx.db).set_announce_channel(at.gid as i64, Some(cid as i64))?;
    Ok(format!("✅ 以后更新公告会发到 <#{cid}>"))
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
    /// 记下要再确认一次的操作，返回确认按钮的编号。
    fn reserve(&mut self, i: &Interaction, at: &At<'_>, now: f64, action: Action) -> String {
        let key = i.id.to_string();
        self.pending.insert(
            key.clone(),
            Pending {
                user: i.user,
                channel: at.cid,
                guild: at.gid,
                expires: now + CONFIRM_SECONDS,
                action,
            },
        );
        format!("sure:{key}")
    }

    fn confirmed(
        &mut self,
        i: &Interaction,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        key: &str,
    ) -> Result<Vec<Value>> {
        let mine = self
            .pending
            .get(key)
            .is_some_and(|p| (p.user, p.channel, p.guild) == (i.user, at.cid, at.gid));
        let Some(p) = mine.then(|| self.pending.remove(key)).flatten() else {
            let notice = "没有清空：超过 60 秒没确认。要清空的话再点一次。";
            return panel::home(at, e, ctx, notice);
        };
        match (p.action, e.memory) {
            (Action::Memories(before), Some(memory)) => {
                let notice = if before != MemoryScope::load(ctx.db, at.gid as i64)? {
                    "⚠️ 没有清空：服务器组刚变过，请重新确认。".into()
                } else {
                    let count = memory.clear(before.scope)?;
                    format!("✅ 已清空长期记忆（{count} 条）")
                };
                lists::memories(at, e, ctx, 0, &notice)
            }
            (Action::Memories(_), None) => lists::memories(at, e, ctx, 0, ""),
            (Action::Chat, _) => {
                let cid = at.cid as i64;
                let linked = ctx.db.sync_of(cid)?.is_some();
                let past = !ctx.db.origin_syncs(cid)?.is_empty();
                e.reset_channel(at.cid)?;
                let notice = if linked {
                    "✅ 已清空本频道的记录和共用摘要。其他频道的消息保留，之后照样连通。"
                } else if past {
                    "✅ 已清空本频道的对话和摘要，以前连通时留下的本频道记录也已删除。"
                } else {
                    "✅ 已清空本频道的对话记录和摘要"
                };
                panel::home(at, e, ctx, notice)
            }
        }
    }

    /// 点了按钮、选了选单。认不出来的返回 None。
    fn press(
        &mut self,
        i: &Interaction,
        click: &Click<'_>,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        input: &AdminInput<'_>,
    ) -> Result<Option<Value>> {
        let view = |blocks| Some(ui::panel(true, Tone::Normal, blocks));
        let picked = i.options["value"].as_str().unwrap_or("");
        let (first, page) = (click.arg(0), click.number(0));
        Ok(match click.verb {
            "home" => view(panel::home(at, e, ctx, "")?),
            "go" | "at" => {
                let Some(scope) = panel::scope(picked, at.gid, at.room) else {
                    return Ok(view(panel::home(at, e, ctx, MOVED)?));
                };
                let at = &At { scope, ..*at };
                if click.verb == "go" {
                    view(panel::home(at, e, ctx, "")?)
                } else {
                    panel::item(at, e, ctx, first, "")?.and_then(view)
                }
            }
            "more" => panel::item(at, e, ctx, picked, "")?.and_then(view),
            "item" => panel::item(at, e, ctx, first, "")?.and_then(view),
            "set" | "put" => {
                let raw = match click.arg(1) {
                    "-" => Value::Null,
                    "" => return Ok(None),
                    value => json!(value),
                };
                let Some(spec) = admin_spec(first).filter(|s| s.key != "persona") else {
                    return Ok(None);
                };
                let notice = change(at, e, ctx, spec, raw)?;
                if click.verb == "set" {
                    view(panel::home(at, e, ctx, &notice)?)
                } else {
                    panel::item(at, e, ctx, first, &notice)?.and_then(view)
                }
            }
            "pace" => match change_pace(at, e, page) {
                Some(notice) => panel::item(at, e, ctx, "proactive", &notice)?.and_then(view),
                None => None,
            },
            "ask" => panel::ask(at, e, first),
            "role" => match panel::scope(first, at.gid, at.room) {
                Some(target) => Some(panel::role(at, e, target, PERSONA_MAX_CHARS)),
                None => view(panel::home(at, e, ctx, MOVED)?),
            },

            "mem" => view(lists::memories(at, e, ctx, page, "")?),
            "mem-pick" => {
                let no = picked.parse().unwrap_or(0);
                match lists::memory(at, e, ctx, no, page)? {
                    Some(blocks) => view(blocks),
                    None => view(lists::memories(at, e, ctx, page, GONE)?),
                }
            }
            "mem-add" => Some(ui::form(
                at.id("mem-new"),
                "记一条长期记忆",
                vec![ui::field(
                    "要记的事",
                    "一条只记一件事",
                    ui::paragraph("text", "", ctx.cfg.engine.memory_entry_chars, true),
                )],
            )),
            "mem-del" => {
                let notice = delete_memory(at, e, ctx, click)?;
                view(lists::memories(at, e, ctx, click.number(2), &notice)?)
            }
            "mem-clear" => {
                let gid = at.gid as i64;
                let before = MemoryScope::load(ctx.db, gid)?;
                let count = match e.memory {
                    Some(memory) => memory.count(before.scope)?,
                    None => 0,
                };
                if count == 0 {
                    return Ok(view(lists::memories(at, e, ctx, 0, "目前没有长期记忆。")?));
                }
                let whose = if before.scope == gid {
                    "本服务器"
                } else {
                    "整个服务器组共用"
                };
                let text = format!(
                    "确定要清空{whose}的全部 {count} 条长期记忆吗？清空以后找不回来，请在 60 秒内确认。"
                );
                let sure = self.reserve(i, at, ctx.now, Action::Memories(before));
                Some(panel::confirm(at, "清空长期记忆", &text, &sure, "mem:0"))
            }

            "int" => view(lists::interests(at, e, ctx, page, "")?),
            "int-pick" => match lists::interest(at, ctx, picked, page)? {
                Some(blocks) => view(blocks),
                None => view(lists::interests(at, e, ctx, page, GONE)?),
            },
            "int-add" => Some(ui::form(
                at.id("int-new"),
                "加一个话题",
                vec![ui::field(
                    "话题",
                    "几个词就够，比如“原神 新版本”“显卡价格”，它搜的时候会自己限定最近几天",
                    ui::input("text", "", 40, true),
                )],
            )),
            "int-del" => {
                let notice = delete_interest(at, ctx, first)?;
                view(lists::interests(at, e, ctx, click.number(1), &notice)?)
            }

            "rem" => view(lists::reminders(at, ctx, page, "")?),
            "rem-pick" => {
                let no = picked.parse().unwrap_or(0);
                match lists::reminder(at, ctx, no, page)? {
                    Some(blocks) => view(blocks),
                    None => view(lists::reminders(at, ctx, page, GONE)?),
                }
            }
            "rem-del" => {
                let no = first.parse().unwrap_or(0);
                let scope = ReminderScope::Guild(at.gid as i64);
                let notice = match e.reminders.cancel(no, scope, ctx.now)? {
                    Some(r) => format!("✅ 已取消：{}", reminder_line(&r, ctx)),
                    None => "这条已经到点或者取消了。".into(),
                };
                view(lists::reminders(at, ctx, click.number(1), &notice)?)
            }

            "img" | "img-pick" => {
                let quiet = !status::on(e, at.room, "images");
                let list = |notice| {
                    let prefix = at.prefix();
                    view(lists::memes(&prefix, ctx.cfg, at.gid, quiet, page, notice))
                };
                if click.verb == "img" {
                    list("")
                } else {
                    match lists::meme(at, ctx.cfg, picked, page) {
                        Some(blocks) => view(blocks),
                        None => list(GONE),
                    }
                }
            }
            "img-add" => Some(lists::add_meme(at, ctx.cfg)),

            "news" => view(panel::news(at, ctx, "")?),
            "news-set" | "news-here" => {
                let target = if click.verb == "news-here" {
                    Some(at.cid)
                } else {
                    announcing(i)
                };
                let notice = announce_to(at, ctx, input, target)?;
                view(panel::news(at, ctx, &notice)?)
            }
            "news-off" => {
                ctx.db.set_announce_channel(at.gid as i64, None)?;
                view(panel::news(at, ctx, "✅ 这个服务器不再收更新公告")?)
            }

            "area" => {
                let text = lists::areas(e, input.guild, at.room);
                view(pages::reading(
                    &at.prefix(),
                    "area",
                    "它会在哪里回应",
                    &text,
                    page,
                ))
            }
            "info" => {
                let text = status::details(e, ctx, at.room)?;
                let title = format!("<#{}> 的详细状态", at.cid);
                view(pages::reading(&at.prefix(), "info", &title, &text, page))
            }
            "wipe" => {
                let text = format!(
                    "确定要清空 <#{}> 的对话记录和摘要吗？它会忘掉这里聊过什么，从头开始。\nDiscord 上的消息不会删，长期记忆、人设和大家的人设卡也都还在。清空以后找不回来，请在 60 秒内确认。",
                    at.cid
                );
                let sure = self.reserve(i, at, ctx.now, Action::Chat);
                Some(panel::confirm(at, "清空记忆", &text, &sure, "home"))
            }
            "sure" => view(self.confirmed(i, at, e, ctx, first)?),
            _ => None,
        })
    }

    /// 交了弹窗。
    fn submit(
        &mut self,
        i: &Interaction,
        click: &Click<'_>,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
    ) -> Result<Option<Vec<Value>>> {
        Ok(match click.verb {
            "fill" => {
                let Some(spec) = admin_spec(click.arg(0)).filter(|s| s.key != "persona") else {
                    return Ok(None);
                };
                let text = i.options["text"].as_str().unwrap_or("").trim();
                let above = persona::above(at.room, at.target(spec.key));
                let raw = if RESET_WORDS.contains(&text) {
                    Value::Null
                } else if text.is_empty() && matches!(spec.kind, Kind::Text(..)) {
                    // 清空就是不要：上一级也没有的话，不用单独记一份空的。
                    match e.settings.get(spec.key, above) {
                        Some(v) if v != "" => json!(""),
                        _ => Value::Null,
                    }
                } else {
                    json!(text)
                };
                let notice = change(at, e, ctx, spec, raw)?;
                panel::item(at, e, ctx, spec.key, &notice)?
            }
            "persona" => {
                let Some(target) = panel::scope(click.arg(0), at.gid, at.room) else {
                    return Ok(Some(panel::home(at, e, ctx, MOVED)?));
                };
                let notice = save_persona(i, e, ctx, target, click.arg(1))?;
                panel::item(at, e, ctx, "persona", &notice)?
            }
            "mem-new" => {
                let notice = add_memory(at, i, e, ctx)?;
                // 新记的排在最后面。
                Some(lists::memories(at, e, ctx, usize::MAX, &notice)?)
            }
            "int-new" => {
                let notice = add_interest(at, i, ctx)?;
                Some(lists::interests(at, e, ctx, 0, &notice)?)
            }
            _ => None,
        })
    }

    pub fn handle(
        &mut self,
        i: &Interaction,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        input: AdminInput<'_>,
    ) -> Result<Value> {
        self.pending.retain(|_, p| p.expires > ctx.now);
        let Some(gid) = authorized(i, input.event, input.guild) else {
            return Ok(reply("需要本服务器的管理服务器权限。"));
        };
        let room = room(i, &input);
        let at = At {
            guild: input.guild,
            gid,
            cid: i.channel,
            room,
            scope: Scope::Channel(i.channel),
        };
        if i.kind == 2 {
            let home = panel::home(&at, e, ctx, "")?;
            return Ok(ui::panel(false, Tone::Normal, home));
        }
        let Some((code, click)) = panel::click(&i.custom_id) else {
            return Ok(reply(EXPIRED));
        };
        let Some(scope) = panel::scope(code, gid, room) else {
            return Ok(if panel::category(code).is_some() {
                ui::panel(true, Tone::Normal, panel::home(&at, e, ctx, MOVED)?)
            } else {
                reply(EXPIRED)
            });
        };
        let at = At { scope, ..at };
        let answer = match i.kind {
            3 => self.press(i, &click, &at, e, ctx, &input)?,
            5 => self
                .submit(i, &click, &at, e, ctx)?
                .map(|blocks| ui::panel(true, Tone::Normal, blocks)),
            _ => None,
        };
        Ok(answer.unwrap_or_else(|| reply(EXPIRED)))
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
