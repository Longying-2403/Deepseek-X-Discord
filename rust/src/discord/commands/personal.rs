//! 个人操作全都从 Discord 交互中确定用户。命令参数不接受其他成员的用户 ID。
mod lists;

use super::{Interaction, choices, modal, reply};
use crate::{
    config::{AppConfig, LEVEL_LABELS, REACH_LEVELS},
    discord::{
        announce::DM_DAYS,
        delivery::reminder_response,
        naming::{foreign, safe, times},
    },
    engine::{Engine, budget::Budget, memory::card_scope, reminders::parse_button},
    prompts::DM_PROMPT_MAX_CHARS,
    settings::Context as Scope,
    store::{Store, preferences::Reach, reminders::ReminderScope},
    textutil::one_line,
};
use rusqlite::Result;
use serde_json::Value;

pub struct Context<'a> {
    pub db: &'a Store,
    pub cfg: &'a AppConfig,
    pub owner: Option<u64>,
    /// 仅含当前用户已确认在内、Bot 也在其中且允许私信的服务器。
    /// 看状态时，原来那个用不了了的话，这里是下次会改用的。
    pub guilds: &'a [(u64, String)],
    pub now: f64,
}

impl Context<'_> {
    fn guild(&self, id: u64) -> Option<&str> {
        self.guilds
            .iter()
            .find(|(gid, _)| *gid == id)
            .map(|(_, name)| name.as_str())
    }
    fn home(&self, i: &Interaction) -> Result<Option<u64>> {
        Ok(self
            .db
            .dm_home(i.user as i64)?
            .map(|(gid, _)| gid as u64)
            .filter(|&gid| self.guild(gid).is_some()))
    }
    fn dm_channel(&self, i: &Interaction) -> Result<Option<u64>> {
        let cid = self
            .db
            .dm_home(i.user as i64)?
            .and_then(|(_, cid)| cid)
            .map(|v| v as u64);
        Ok(cid.filter(|&c| i.guild.is_some() || c == i.channel))
    }
    fn privacy(&self, guild: u64) -> Result<String> {
        let mut msg = String::from(
            "私信里聊的事可能记进服务器的长期记忆和你的人设卡。标为敏感的私信记忆只在私信中使用，其余内容在服务器里叫它时也可能被提起。可用 /ds-dm 记忆 检查标记。",
        );
        if self.cfg.bot.shared_cards {
            msg.push_str("\n你的人设卡由所有服务器共用。");
        }
        if self.db.group_of(guild as i64)?.is_some() {
            msg.push_str("\n这个服务器属于服务器组，组内共用长期记忆。组内其他服务器也可能提及私信中聊过的事。");
        }
        Ok(msg)
    }
}

fn server(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let want = i.options["服务器"].as_str().unwrap_or_default().trim();
    let selected = if want.is_empty() {
        i.guild
    } else if let Ok(gid) = want.parse::<u64>() {
        Some(gid)
    } else {
        let mut matching = ctx.guilds.iter().filter(|(_, name)| name == want);
        let first = matching.next().map(|(id, _)| *id);
        if matching.next().is_some() {
            return Ok(reply("有同名服务器，请从列表中选择。"));
        }
        first
    };
    let Some(gid) = selected.filter(|&id| id > 0 && id <= i64::MAX as u64) else {
        return Ok(reply("请从列表里选择你和它都在、并且开着私信的服务器。"));
    };
    if i.guild == Some(gid) && !dm_open(e, gid) {
        return Ok(reply(
            "这个服务器关掉了私信（管理员可以用 `/dsadmin 设置 参数:私信 值:开` 打开）。",
        ));
    }
    let Some(name) = ctx.guild(gid) else {
        return Ok(reply(
            "没有找到可用的共同服务器。请稍后重试或从列表中选择。",
        ));
    };
    if !dm_open(e, gid) {
        return Ok(reply("这个服务器关闭了私信。"));
    }
    let user = i.user as i64;
    let old = ctx.db.dm_home(user)?;
    let mut bound = old.and_then(|(_, c)| c).map(|c| c as u64);
    if i.guild.is_none()
        && bound.is_some_and(|c| c != i.channel)
        && let Some((home, _)) = old
    {
        // 数据搬给另一个 Bot 用以后，和同一个人的私信频道号会变。
        let taken = ctx.db.dm_homes()?.get(&(i.channel as i64)).copied();
        if taken.is_some_and(|(other, _)| other != user) {
            return Ok(reply("私信频道已变化，请重新发起命令。"));
        }
        if let Some(before) = bound.filter(|_| home != gid as i64) {
            e.reset_channel(before)?;
        }
        ctx.db.set_dm_home(user, home, Some(i.channel as i64))?;
        bound = Some(i.channel);
    }
    let changed = old.is_none_or(|(id, _)| id != gid as i64);
    if changed || bound.is_none() {
        if let Some(cid) = bound.or_else(|| i.guild.is_none().then_some(i.channel)) {
            e.move_dm(cid, i.user, gid)?;
        } else {
            ctx.db.set_dm_home(user, gid as i64, None)?;
        }
    }
    let cleared = if changed && bound.is_some() {
        "已清空之前的私信聊天记录，服务器记忆不受影响。"
    } else {
        ""
    };
    Ok(reply(format!(
        "私信使用「{}」的人设和长期记忆。{cleared}\n{}",
        one_line(name, 100),
        ctx.privacy(gid)?
    )))
}

fn scope(guild: u64) -> Scope {
    Scope {
        guild_id: Some(guild),
        ..Default::default()
    }
}
fn dm_open(e: &Engine<'_>, guild: u64) -> bool {
    e.settings.get("dm", scope(guild)) == Some(&Value::Bool(true))
}

/// 他的主动私信现在怎么样。发不了的时候说清楚为什么。
fn reach_text(e: &Engine<'_>, ctx: &Context<'_>, user: i64) -> Result<String> {
    let current = ctx.db.dm_reach(user)?;
    let level = current.as_ref().map_or("off", |r| r.level.as_str());
    let (Some(reach), Some(&(_, (low, high, least, most)))) = (
        &current,
        REACH_LEVELS.iter().find(|(code, _)| *code == level),
    ) else {
        return Ok("主动私信：关（`/ds-dm 主动 档位:低/中/高` 打开：你一阵子没找它，它会自己来找你说句话）".into());
    };
    let label = LEVEL_LABELS.iter().find(|(code, _)| *code == level);
    let window = match (reach.from_hour, reach.until_hour) {
        (Some(a), Some(b)) if a != b => {
            format!("{a} 点到{} {b} 点", if a > b { "第二天" } else { "" })
        }
        _ => "全天".into(),
    };
    let mut text = format!(
        "主动私信：{} · 你 {low}～{high} 小时没找它，它会来找你说句话，一天最多 {} · 时段：{window} · 连着 {} 次你都没回就先停下，等你说话了再继续",
        label.map_or(level, |(_, name)| name),
        times(least, most),
        ctx.cfg.engine.reach_max_unanswered.max(1)
    );
    match ctx.db.dm_home(user)? {
        None | Some((_, None)) => {
            text.push_str("\n⚠️ 你还没私信过它：先私信它说句话，它才知道往哪发。");
        }
        Some((gid, _)) if !dm_open(e, gid as u64) => {
            text.push_str(
                "\n⚠️ 你的私信现在用的那个服务器关掉了私信，它发不了：用 `/ds-dm 服务器` 换一个。",
            );
        }
        _ => {}
    }
    Ok(text)
}
fn news_text(off: bool) -> String {
    if off {
        "更新公告：关（bot 主人发更新公告时不会私信你；想收：`/ds-dm 更新公告 值:开`）".into()
    } else {
        format!(
            "更新公告：开（bot 主人发更新公告时私信你一份，最近 {DM_DAYS} 天私信过它才会收到；不想收：`/ds-dm 更新公告 值:关`）"
        )
    }
}

fn reach(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let user = i.user as i64;
    let old = ctx.db.dm_reach(user)?;
    let level = i.options["档位"].as_str();
    let from = i.options["从几点"].as_i64();
    let until = i.options["到几点"].as_i64();
    if level.is_none() && from.is_none() && until.is_none() {
        return Ok(reply(reach_text(e, ctx, user)?));
    }
    if from.is_some() != until.is_some() {
        return Ok(reply(
            "请同时填写「从几点」和「到几点」。两项都填 0 表示全天。",
        ));
    }
    let Some(level) = level.or_else(|| old.as_ref().map(|r| r.level.as_str())) else {
        return Ok(reply("请先选择主动私信档位。"));
    };
    if level == "off" {
        ctx.db.set_dm_reach(user, None)?;
        if let Some(cid) = ctx.dm_channel(i)? {
            ctx.db.clear_interests(cid as i64)?;
        }
        e.invalidate_dm_preferences(i.user);
        return Ok(reply(
            "主动私信已关闭，相关兴趣和链接已清除。你发私信时它照常回复。",
        ));
    }
    let (from_hour, until_hour) = if from.is_none() {
        old.as_ref()
            .map(|r| (r.from_hour, r.until_hour))
            .unwrap_or_default()
    } else if from == until {
        (None, None)
    } else {
        (from, until)
    };
    let next = Reach {
        level: level.to_owned(),
        from_hour,
        until_hour,
    };
    ctx.db.set_dm_reach(user, Some(&next))?;
    e.invalidate_dm_preferences(i.user);
    Ok(reply(format!(
        "{}\n它会自己决定说什么：问候、接着你们以前聊过的事问一句，有时去搜一条你感兴趣的新鲜事（话题是从你们的私信里看出来的，只拿公开的兴趣去搜，不拿你的私事）。每发一次算一次花费，算进你今天的私信额度。随时可以用 `/ds-dm 主动 档位:关` 关掉。",
        reach_text(e, ctx, user)?
    )))
}

/// 私信原来用的服务器用不了了：为什么，下次私信会怎样。
fn moved_text(e: &Engine<'_>, ctx: &Context<'_>, old: i64, recorded: bool) -> String {
    let why = match e.guild_names.get(&old) {
        None => "⚠️ 它已经不在私信原来用的那个服务器里了。".to_owned(),
        Some(name) if !dm_open(e, old as u64) => {
            format!("⚠️ 私信原来用的「{}」现在关掉了私信。", safe(name))
        }
        Some(name) => format!("⚠️ 你已经不在私信原来用的「{}」里了。", safe(name)),
    };
    let next = match ctx.guilds.first() {
        None => "现在没有别的你和它都在、开着私信的服务器，私信暂时聊不了。".to_owned(),
        Some((_, name)) => format!(
            "下次私信时会改用「{}」{}（也可以用 `/ds-dm 服务器` 自己选）。",
            safe(name),
            if recorded {
                "，私信记录会清空"
            } else {
                ""
            }
        ),
    };
    why + &next
}

fn status(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let Some((gid, cid)) = ctx.db.dm_home(i.user as i64)? else {
        return Ok(reply(
            "还没有选择私信服务器。用 /ds-dm 服务器 选择，或者直接发私信。",
        ));
    };
    let Some(name) = ctx.guild(gid as u64) else {
        return Ok(reply(moved_text(e, ctx, gid, cid.is_some())));
    };
    let user = i.user as i64;
    let prompt = if ctx.db.dm_prompt(user, gid)?.is_empty() {
        "未设置"
    } else {
        "已设置"
    };
    let day = Budget::new(ctx.db, ctx.cfg)?.day(ctx.now)?;
    let (spent, estimates) = cid
        .map(|id| ctx.db.channel_spending(&day, id))
        .transpose()?
        .unwrap_or_default();
    let mut lines = vec![
        format!("私信使用「{}」。个人提示词{prompt}。", one_line(name, 100)),
        ctx.privacy(gid as u64)?,
    ];
    if let Some(mem) = e.memory {
        let items = mem.dm_entries(user)?;
        let hidden = items.iter().filter(|m| m.sensitive).count();
        let shared = items
            .iter()
            .filter(|m| !m.sensitive && m.shared_as.is_some())
            .count();
        let enabled = e
            .settings
            .get("dm_memory", scope(gid as u64))
            .and_then(Value::as_bool)
            == Some(true);
        lines.push(if enabled {
            format!(
                "私信记忆共 {} 条，敏感 {hidden} 条，可共享 {shared} 条。",
                items.len()
            )
        } else {
            "该服务器关闭了私信记忆。已有记录仍可用 /ds-dm 记忆 管理。".into()
        });
    }
    lines.push(reach_text(e, ctx, user)?);
    lines.push(news_text(ctx.db.announce_off(user)?));
    let limit = e
        .settings
        .get("dm_daily_budget_usd", scope(gid as u64))
        .and_then(Value::as_f64)
        .unwrap_or_default();
    let cap = if ctx.owner == Some(i.user) {
        "（主人不受每人上限限制）".into()
    } else {
        format!(" / ${limit}")
    };
    lines.push(format!(
        "今日私信费用 ${spent:.4}{cap}{}",
        super::estimate_note(estimates)
    ));
    Ok(reply(lines.join("\n")))
}

fn modal_id(kind: &str, user: u64, guild: u64, now: f64) -> String {
    format!("ds:{kind}:{user}:{guild}:{}", now as u64 + 900)
}
fn prompt(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let Some((guild, _)) = ctx.db.dm_home(i.user as i64)? else {
        return Ok(reply(
            "请先用 /ds-dm 服务器 选定私信服务器，再来设置个人提示词。",
        ));
    };
    let gid = guild as u64;
    let Some(name) = ctx.guild(gid) else {
        return Ok(reply("当前私信服务器不可用，请用 /ds-dm 服务器 重新选择。"));
    };
    let current = ctx.db.dm_prompt(i.user as i64, guild)?;
    if i.kind == 5 {
        let Some(text) = i.options["text"].as_str().map(str::trim) else {
            return Ok(reply("表单没有文本框，这次没有保存。"));
        };
        if text.chars().count() > DM_PROMPT_MAX_CHARS {
            return Ok(reply(format!("个人提示词最多 {DM_PROMPT_MAX_CHARS} 字。")));
        }
        if current != text {
            ctx.db.set_dm_prompt(i.user as i64, guild, text)?;
            e.invalidate_dm_preferences(i.user);
        }
        let done = if text.is_empty() { "清除" } else { "保存" };
        return Ok(reply(format!(
            "已{done}个人提示词，下次私信生效。服务器人设、个人记忆和人设卡不受影响。"
        )));
    }
    let mut form = modal(
        &modal_id("prompt", i.user, gid, ctx.now),
        &format!("个人提示词 · {}", one_line(name, 18)),
        "补充服务器人设（留空提交可清除）",
        &current,
        DM_PROMPT_MAX_CHARS,
    );
    form["data"]["components"][0]["description"] =
        "只影响你的私信。按服务器分别保存，个人记忆和人设卡仍按原设置更新。".into();
    Ok(form)
}

fn card(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let Some(cards) = e.cards else {
        return Ok(reply("人设卡没有启用。"));
    };
    let Some(gid) = i.guild.or(ctx.home(i)?) else {
        return Ok(reply("请先用 /ds-dm 服务器 选定服务器，再来编辑人设卡。"));
    };
    let guild = gid as i64;
    let user = i.user as i64;
    let target = card_scope(ctx.db, Some(cards), guild)?;
    let current = cards.get(target, user)?;
    let limit = ctx.cfg.engine.card_max_chars.clamp(1, 4000);
    let op = i.options["操作"].as_str().unwrap_or("edit");
    if i.kind != 5 {
        match op {
            "clear" => {
                return Ok(reply(if cards.delete(target, user, ctx.now)? {
                    "已删除你的人设卡和旧版本。"
                } else {
                    "你还没有人设卡。"
                }));
            }
            "undo" => {}
            _ => {
                let text = current.as_ref().map_or("", |c| c.text.as_str());
                let mut form = modal(
                    &format!("{}:{target}", modal_id("card", i.user, gid, ctx.now)),
                    "我的人设卡",
                    "人设卡（留空提交可删除）",
                    text,
                    limit,
                );
                let area = if target == 0 {
                    "所有服务器共用这张卡。"
                } else if target < 0 {
                    "这个服务器组共用这张卡。"
                } else {
                    ""
                };
                form["data"]["components"][0]["description"] =
                    format!("{area}只有你能查看、修改原文。别人问起时，它可能用自己的话概述。")
                        .into();
                return Ok(form);
            }
        }
    }
    let undo = i.kind != 5;
    let Some(text) = i.options["text"].as_str().or(undo.then_some("")) else {
        return Ok(reply("表单不完整，未修改人设卡。"));
    };
    if text.chars().count() > limit {
        return Ok(reply(format!("人设卡最多 {limit} 字。")));
    }
    let mut name = one_line(&i.display_name, 32);
    if target != guild && (undo || !text.trim().is_empty()) {
        cards.note_seen(
            target,
            user,
            guild,
            if i.guild.is_none() { "" } else { &name },
        )?;
        let first = target < 0 && ctx.db.group_members(target)?.first() == Some(&guild);
        if (!first || i.guild.is_none())
            && let Some(c) = current
        {
            name = c.name;
        }
    }
    if undo {
        let swap = cards.swaps_on_restore(target, user)?;
        return Ok(reply(
            match cards.restore_previous(target, user, &name, ctx.now)? {
                Some(old) => format!(
                    "{}。\n>>> {old}",
                    if swap {
                        "已切换到合并时保留的另一张卡，原卡保留为旧版本"
                    } else {
                        "已改回上一版"
                    }
                ),
                None => "没有更早的版本了。".into(),
            },
        ));
    }
    let changed = cards.put(target, user, &name, text, "command", ctx.now)?;
    let mut result = match (changed, text.trim().is_empty()) {
        (true, true) => "已删除人设卡。可用 /ds-rp 改回上一版。",
        (true, false) => "人设卡已保存。",
        (false, true) => "你还没有人设卡。",
        (false, false) => "人设卡没有改动。",
    }
    .to_owned();
    let room = e.places.get(&i.channel).map(|(p, _)| p);
    let place = Scope {
        guild_id: Some(gid),
        channel_id: i.guild.map(|_| i.channel),
        parent_id: room.and_then(|p| p.parent_id),
        category_id: room.and_then(|p| p.category_id),
    };
    if !text.trim().is_empty() && e.settings.get("cards", place) == Some(&Value::Bool(false)) {
        result.push_str("这里关闭了人设卡，暂时不会用上。");
    } else if !text.trim().is_empty()
        && target != 0
        && i.guild.is_some()
        && foreign(e, ctx.db, i.channel, gid)?
    {
        // 和别的服务器的频道连通了、人设卡各服务器一张：这里不附人设卡。
        result.push_str("\n（这个频道和别的服务器的频道连通了，人设卡在这里不会用；这个服务器别的频道照常用。）");
    }
    Ok(reply(result))
}

fn submit(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let fields = i.custom_id.split(':').collect::<Vec<_>>();
    let ["ds", kind, actor, guild, deadline, tail @ ..] = fields.as_slice() else {
        return Ok(reply("表单已失效。"));
    };
    let expiry = deadline.parse::<u64>().unwrap_or_default();
    if actor.parse::<u64>().ok() != Some(i.user)
        || expiry <= ctx.now as u64
        || expiry.saturating_sub(ctx.now as u64) > 900
    {
        return Ok(reply("表单已过期或不属于你，请重新打开。"));
    }
    let home = ctx.home(i)?;
    let gid = if *kind == "card" {
        i.guild.or(home)
    } else {
        home
    };
    let Some(gid) = gid.filter(|g| guild.parse::<u64>().ok() == Some(*g)) else {
        return Ok(reply(
            "服务器已变化或当前不可用，这次没有保存。请重新打开表单。",
        ));
    };
    if *kind == "card" {
        // 编辑期间服务器可能加入或退出服务器组，不能把旧服内容写入另一份共享卡。
        let current = card_scope(ctx.db, e.cards, gid as i64)?;
        if tail.len() != 1 || tail[0].parse::<i64>().ok() != Some(current) {
            return Ok(reply("人设卡的共享范围已改变，请重新打开表单。"));
        }
        card(i, e, ctx)
    } else if *kind == "prompt" && tail.is_empty() {
        prompt(i, e, ctx)
    } else {
        Ok(reply("表单已失效。"))
    }
}

/// Some 为完整交互响应。None 交给服务器管理或主人命令分派器。
pub fn personal(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<Option<Value>> {
    let user = i.user as i64;
    if i.kind == 3 {
        if let Some((accept, rid)) = parse_button(&i.custom_id) {
            if let Some(r) = ctx.db.reminder(rid)?
                && (r.channel_id != i.channel as i64
                    || if r.private {
                        i.guild.is_some()
                    } else {
                        i.guild != Some(r.guild_id as u64)
                    })
            {
                return Ok(Some(reply("这张提醒卡不属于这里。")));
            }
            let (text, replace) = e.reminders.decide(rid, user, accept, ctx.now)?;
            return Ok(Some(reminder_response(&text, replace)));
        }
        if i.custom_id.starts_with("ds:page:") {
            return lists::flip(i, e, ctx).map(Some);
        }
    }
    if i.kind == 5 && (i.custom_id.starts_with("ds:card:") || i.custom_id.starts_with("ds:prompt:"))
    {
        return submit(i, e, ctx).map(Some);
    }
    if i.command == "ds-music" {
        return Ok(Some(if i.kind == 4 {
            choices(Vec::new())
        } else {
            reply("点歌没有启用。")
        }));
    }
    if i.command == "ds-rp" {
        return card(i, e, ctx).map(Some);
    }
    if i.command != "ds-dm" {
        return Ok(None);
    }
    if i.kind == 4 {
        return lists::autocomplete(i, e, ctx).map(Some);
    }
    let result = match i.path.as_str() {
        "服务器" => server(i, e, ctx)?,
        "个人提示词" => prompt(i, e, ctx)?,
        "状态" => status(i, e, ctx)?,
        "主动" => reach(i, e, ctx)?,
        "记忆" => lists::memory(i, e, ctx)?,
        "提醒 查看" => lists::reminders(i, ctx, 0)?,
        "提醒 取消" => {
            let rid = i.options["编号"].as_i64().unwrap_or_default();
            let gone = (e.reminders).cancel(rid, ReminderScope::Owner(user), ctx.now)?;
            reply(match gone {
                Some(r) => format!("已取消：{}", lists::reminder_label(&r, i, ctx)),
                None => "没有这一条（从“编号”一栏列出来的里面选；已经到点、已经取消的不在里面）。"
                    .into(),
            })
        }
        "更新公告" => {
            if let Some(value) = i.options["值"].as_str() {
                ctx.db.set_announce_off(user, value == "off")?;
            }
            reply(news_text(ctx.db.announce_off(user)?))
        }
        "清空" => {
            if let Some(cid) = ctx.dm_channel(i)? {
                e.reset_channel(cid)?;
                reply("已清空私信聊天记录。长期记忆、人设卡、私信记忆和个人提示词不受影响。")
            } else {
                reply("还没有私信聊天记录。")
            }
        }
        _ => reply("请重新选择命令。"),
    };
    Ok(Some(result))
}
