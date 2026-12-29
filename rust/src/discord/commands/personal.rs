//! /ds 面板：每个人自己的人设卡、私信、记忆和提醒。
//! 改的都是按按钮的那个人自己的东西，按钮编号里不写用户 ID，写了也不认。
mod lists;
mod panel;

use super::{Interaction, reply};
use crate::{
    config::{AppConfig, REACH_LEVELS, level_name},
    discord::{
        delivery::reminder_response,
        naming::{foreign, safe},
        pages::{Click, tag},
        ui::{self, Tone},
    },
    engine::{Engine, memory::card_scope, reminders::parse_button},
    prompts::DM_PROMPT_MAX_CHARS,
    settings::Context as Scope,
    store::{
        CardStore, Store, cards::Card, memories::DmMemory, preferences::Reach,
        reminders::ReminderScope,
    },
    textutil::one_line,
};
use rusqlite::Result;
use serde_json::Value;

const PREFIX: &str = "p8me:";
/// 弹窗、确认按钮开着多久还算数。
const FORM_SECONDS: u64 = 900;
const EXPIRED: &str = "这个按钮已经过期了，请重新输入 /ds。";
const GONE: &str = "这一条已经不在了，或者刚刚变过，请重新选。";
const UNSURE: &str = "⚠️ 暂时查不到你在哪些服务器里，这次没有改动。请过一会儿再试。";

pub struct Context<'a> {
    pub db: &'a Store,
    pub cfg: &'a AppConfig,
    pub owner: Option<u64>,
    /// 仅含当前用户已确认在内、Bot 也在其中且允许私信的服务器。
    /// 私信用的那个用不了了的话，这里是下次会改用的。None 是一时查不到。
    pub guilds: Option<&'a [(u64, String)]>,
    pub now: f64,
}

impl Context<'_> {
    fn guild(&self, id: u64) -> Option<&str> {
        self.guilds?
            .iter()
            .find(|(gid, _)| *gid == id)
            .map(|(_, name)| name.as_str())
    }

    fn dm_channel(&self, i: &Interaction) -> Result<Option<u64>> {
        let cid = self
            .db
            .dm_home(i.user as i64)?
            .and_then(|(_, cid)| cid)
            .map(|v| v as u64);
        Ok(cid.filter(|&c| i.guild.is_some() || c == i.channel))
    }

    fn deadline(&self) -> u64 {
        self.now as u64 + FORM_SECONDS
    }

    fn open(&self, deadline: &str) -> bool {
        let left = (deadline.parse::<u64>().unwrap_or(0)).saturating_sub(self.now as u64);
        (1..=FORM_SECONDS).contains(&left)
    }
}

/// 办这件事之前，要先问清楚他在哪些服务器里。
pub(in crate::discord) enum Need<'a> {
    Nothing,
    /// 私信用的那个服务器。用不了了的话，看看下次会改用哪个。
    Home,
    /// 私信用的那个服务器，那边关掉了私信也算。
    Card,
    Server(u64),
    /// 名字里带这几个字、他能选的服务器。
    List(&'a str),
}

pub(in crate::discord) fn need(i: &Interaction) -> Need<'_> {
    let Some(what) = i.custom_id.strip_prefix(PREFIX) else {
        return match i.command.as_str() {
            "ds" => Need::Home,
            _ => Need::Nothing,
        };
    };
    let click = Click::of(what);
    let server = |id: &str| id.parse().map_or(Need::Nothing, Need::Server);
    match click.verb {
        "home" | "news" | "prompt" | "prompt-save" | "wipe-sure" => Need::Home,
        "dm" => Need::List(""),
        "dm-find" => Need::List(i.options["text"].as_str().unwrap_or("").trim()),
        "dm-set" => server(i.options["value"].as_str().unwrap_or("")),
        "dm-sure" => server(click.arg(0)),
        "card" | "card-edit" | "card-save" | "card-undo" | "card-del" | "card-sure"
            if i.guild.is_none() =>
        {
            Need::Card
        }
        _ => Need::Nothing,
    }
}

/// 办完以后，还没处理的私信要跟着收拾。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    None,
    /// 私信换了服务器。
    Moved,
    /// 私信记录清空了。
    Wiped,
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

fn id(what: &str) -> String {
    format!("{PREFIX}{what}")
}

/// 现在说的是哪张卡：在服务器里就是那里用的那张，在私信里是私信用的那个服务器的。
struct Own<'a> {
    cards: &'a CardStore,
    guild: i64,
    /// 0 是所有服务器共用的，负数是服务器组共用的。
    scope: i64,
    card: Option<Card>,
}

impl<'a> Own<'a> {
    fn find(
        i: &Interaction,
        e: &Engine<'a>,
        ctx: &Context<'_>,
    ) -> Result<std::result::Result<Self, &'static str>> {
        let Some(cards) = e.cards else {
            return Ok(Err("人设卡没有启用。"));
        };
        let guild = match (i.guild, ctx.db.dm_home(i.user as i64)?) {
            (Some(guild), _) => guild,
            (None, None) => return Ok(Err("先选好私信用哪个服务器，再来写人设卡。")),
            (None, Some(_)) if ctx.guilds.is_none() => return Ok(Err(UNSURE)),
            (None, Some((home, _))) if ctx.guild(home as u64).is_none() => {
                return Ok(Err("私信用的那个服务器用不了了，先换一个，再来写人设卡。"));
            }
            (None, Some((home, _))) => home as u64,
        } as i64;
        let scope = card_scope(ctx.db, Some(cards), guild)?;
        let card = cards.get(scope, i.user as i64)?;
        Ok(Ok(Self {
            cards,
            guild,
            scope,
            card,
        }))
    }

    /// 还有没有更早的版本能改回去。
    fn older(&self, user: i64) -> Result<bool> {
        let texts = self.cards.own_texts(self.scope, user)?.len();
        Ok(texts > usize::from(self.card.is_some()))
    }

    /// 卡上写的名字。几个服务器共用一张时，还要记下他在这里出现过。
    fn sign(&self, i: &Interaction, ctx: &Context<'_>) -> Result<String> {
        let mut name = one_line(&i.display_name, 32);
        if self.scope == self.guild {
            return Ok(name);
        }
        let seen = if i.guild.is_none() { "" } else { &name };
        (self.cards).note_seen(self.scope, i.user as i64, self.guild, seen)?;
        let first =
            self.scope < 0 && ctx.db.group_members(self.scope)?.first() == Some(&self.guild);
        if (!first || i.guild.is_none())
            && let Some(card) = &self.card
        {
            name.clone_from(&card.name);
        }
        Ok(name)
    }

    fn save(
        &self,
        i: &Interaction,
        e: &Engine<'_>,
        ctx: &Context<'_>,
        text: &str,
    ) -> Result<String> {
        let limit = panel::card_limit(ctx);
        if text.chars().count() > limit {
            return Ok(format!("⚠️ 没存：人设卡最多 {limit} 字。"));
        }
        let empty = text.trim().is_empty();
        let name = if empty {
            one_line(&i.display_name, 32)
        } else {
            self.sign(i, ctx)?
        };
        let user = i.user as i64;
        let changed = (self.cards).put(self.scope, user, &name, text, "command", ctx.now)?;
        let mut done = match (changed, empty) {
            (true, true) => "✅ 人设卡删掉了。后悔的话还能改回上一版",
            (true, false) => "✅ 人设卡存好了",
            (false, true) => "你还没有人设卡",
            (false, false) => "人设卡没有改动",
        }
        .to_owned();
        if !empty && let Some(why) = self.unused(i, e, ctx)? {
            done = format!("{done}\n{why}");
        }
        Ok(done)
    }

    /// 存是存了，这里却用不上的时候，说清楚为什么。
    fn unused(
        &self,
        i: &Interaction,
        e: &Engine<'_>,
        ctx: &Context<'_>,
    ) -> Result<Option<&'static str>> {
        let guild = self.guild as u64;
        let room = e.places.get(&i.channel).map(|(p, _)| p);
        let place = Scope {
            guild_id: Some(guild),
            channel_id: i.guild.map(|_| i.channel),
            parent_id: room.and_then(|p| p.parent_id),
            category_id: room.and_then(|p| p.category_id),
        };
        if e.settings.get("cards", place) == Some(&Value::Bool(false)) {
            return Ok(Some("⚠️ 这里关掉了人设卡，暂时不会用上。"));
        }
        // 和别的服务器的频道连通了、人设卡各服务器一张：这里不附人设卡。
        let linked = self.scope != 0 && i.guild.is_some() && foreign(e, ctx.db, i.channel, guild)?;
        Ok(linked.then_some(
            "⚠️ 这个频道和别的服务器的频道连通了，人设卡在这里不会用；这个服务器别的频道照常用。",
        ))
    }

    fn undo(&self, i: &Interaction, ctx: &Context<'_>) -> Result<String> {
        let user = i.user as i64;
        let name = self.sign(i, ctx)?;
        let swap = self.cards.swaps_on_restore(self.scope, user)?;
        let old = (self.cards).restore_previous(self.scope, user, &name, ctx.now)?;
        Ok(match old {
            None => "没有更早的版本了",
            Some(_) if swap => "✅ 换成合并时留下的另一张了，原来那张存成了旧版本",
            Some(_) => "✅ 已改回上一版",
        }
        .into())
    }
}

/// 换私信用的服务器。换掉就找不回私信记录，所以先问一声。
enum Switch {
    Done(String),
    Ask(String),
    Refused(&'static str),
}

fn switch(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    gid: u64,
    sure: bool,
) -> Result<Switch> {
    if ctx.guilds.is_none() {
        return Ok(Switch::Refused(UNSURE));
    }
    let Some(name) = ctx.guild(gid).filter(|_| dm_open(e, gid)) else {
        return Ok(Switch::Refused(
            "⚠️ 没有换：你或者它已经不在那个服务器里，或者那边关掉了私信。请重新选。",
        ));
    };
    let user = i.user as i64;
    let old = ctx.db.dm_home(user)?;
    let changed = old.is_none_or(|(id, _)| id != gid as i64);
    let mut bound = old.and_then(|(_, c)| c).map(|c| c as u64);
    if changed && bound.is_some() && !sure {
        return Ok(Switch::Ask(name.to_owned()));
    }
    if i.guild.is_none()
        && bound.is_some_and(|c| c != i.channel)
        && let Some((home, _)) = old
    {
        // 数据搬给另一个 Bot 用以后，和同一个人的私信频道号会变。
        let taken = ctx.db.dm_homes()?.get(&(i.channel as i64)).copied();
        if taken.is_some_and(|(other, _)| other != user) {
            return Ok(Switch::Refused("⚠️ 私信频道变了，请重新输入 /ds。"));
        }
        if let Some(before) = bound.filter(|_| changed) {
            e.reset_channel(before)?;
        }
        ctx.db.set_dm_home(user, home, Some(i.channel as i64))?;
        bound = Some(i.channel);
    }
    if changed || bound.is_none() {
        if let Some(cid) = bound.or_else(|| i.guild.is_none().then_some(i.channel)) {
            e.move_dm(cid, i.user, gid)?;
        } else {
            ctx.db.set_dm_home(user, gid as i64, None)?;
        }
    }
    let cleared = if changed && bound.is_some() {
        "，之前的私信聊天记录清空了"
    } else {
        ""
    };
    Ok(Switch::Done(format!(
        "✅ 私信现在用「{}」的人设和长期记忆{cleared}",
        safe(name)
    )))
}

fn save_prompt(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>, gid: u64) -> Result<String> {
    let user = i.user as i64;
    let Some(text) = i.options["text"].as_str().map(str::trim) else {
        return Ok("⚠️ 没有收到内容，这次没有保存。".into());
    };
    if text.chars().count() > DM_PROMPT_MAX_CHARS {
        return Ok(format!(
            "⚠️ 没存：个人提示词最多 {DM_PROMPT_MAX_CHARS} 字。"
        ));
    }
    if ctx.db.dm_prompt(user, gid as i64)? != text {
        ctx.db.set_dm_prompt(user, gid as i64, text)?;
        e.invalidate_dm_preferences(i.user);
    }
    Ok(if text.is_empty() {
        "✅ 个人提示词清掉了，下次私信生效"
    } else {
        "✅ 个人提示词存好了，下次私信生效"
    }
    .into())
}

/// 主动私信开到哪一档。时段照旧。
fn set_reach(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    level: &str,
) -> Result<Option<String>> {
    let user = i.user as i64;
    let notice = if level == "off" {
        ctx.db.set_dm_reach(user, None)?;
        if let Some(cid) = ctx.dm_channel(i)? {
            ctx.db.clear_interests(cid as i64)?;
        }
        "✅ 主动私信关掉了，记下的兴趣也删了。你私信它时照常回复".to_owned()
    } else {
        if !REACH_LEVELS.iter().any(|(code, _)| *code == level) {
            return Ok(None);
        }
        let (from_hour, until_hour) = (ctx.db.dm_reach(user)?)
            .map(|r| (r.from_hour, r.until_hour))
            .unwrap_or_default();
        let next = Reach {
            level: level.to_owned(),
            from_hour,
            until_hour,
        };
        ctx.db.set_dm_reach(user, Some(&next))?;
        format!("✅ 主动私信改成了「{}」", level_name(level))
    };
    e.invalidate_dm_preferences(i.user);
    Ok(Some(notice))
}

/// 几点到几点之间才发。两个钟点一样就是全天。
fn set_hours(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>) -> Result<String> {
    let hour = |key: &str| {
        let text = i.options[key].as_str()?;
        text.parse::<i64>().ok().filter(|h| (0..24).contains(h))
    };
    let (Some(from), Some(until)) = (hour("from"), hour("until")) else {
        return Ok("⚠️ 没改：两个钟点都要选。".into());
    };
    let user = i.user as i64;
    let Some(old) = ctx.db.dm_reach(user)? else {
        return Ok("⚠️ 没改：主动私信还关着，先选一档。".into());
    };
    let whole = from == until;
    let next = Reach {
        from_hour: (!whole).then_some(from),
        until_hour: (!whole).then_some(until),
        ..old
    };
    ctx.db.set_dm_reach(user, Some(&next))?;
    e.invalidate_dm_preferences(i.user);
    Ok(format!("✅ 时段改成了：{}", panel::window(&next)))
}

/// 点开以后内容变过，编号对应的可能已经是另一条了，就不动它。
fn picked_memory(i: &Interaction, e: &Engine<'_>, click: &Click<'_>) -> Result<Option<DmMemory>> {
    let (Some(memory), Ok(no)) = (e.memory, click.arg(0).parse()) else {
        return Ok(None);
    };
    let found = memory.dm_get(i.user as i64, no)?;
    Ok(found.filter(|m| tag(&m.text) == click.arg(1)))
}

fn change_memory(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    click: &Click<'_>,
) -> Result<Vec<Value>> {
    let page = click.number(2);
    let Some(m) = picked_memory(i, e, click)? else {
        return lists::memories(i, e, ctx, page, GONE);
    };
    let (user, no) = (i.user as i64, m.no);
    let notice = match click.verb {
        "mem-del" => {
            e.delete_dm_memory(user, no)?;
            let done = format!("✅ 已删掉第 {no} 条：{}", safe(&m.text));
            return lists::memories(i, e, ctx, page, &done);
        }
        "mem-hide" => {
            e.edit_dm_memory(user, no, None, Some(true), ctx.now)?;
            "✅ 已设为敏感，以后只在私信里用"
        }
        "mem-show" => {
            e.edit_dm_memory(user, no, None, Some(false), ctx.now)?;
            "✅ 已设为不敏感，你在服务器里叫它时也可能用上"
        }
        "mem-keep" => {
            e.share_dm_memory(user, no, None)?;
            "✅ 已取消共享。你在服务器里叫它时仍可能用到"
        }
        _ if m.sensitive => "⚠️ 敏感的不能共享，先改成不敏感",
        _ => {
            let name = one_line(&i.display_name, 32);
            e.share_dm_memory(user, no, Some(&name))?;
            "✅ 已设为可共享。它在私信用的服务器（和它连成一组的）里可能自己提起，频道里的人都看得到"
        }
    };
    Ok(match lists::memory(i, e, no, page, notice)? {
        Some(blocks) => blocks,
        None => lists::memories(i, e, ctx, page, GONE)?,
    })
}

/// 点了按钮、选了选单、交了弹窗。认不出来的返回 None。
fn act(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    click: &Click<'_>,
) -> Result<Option<(Value, Effect)>> {
    let user = i.user as i64;
    let view = |blocks| ui::panel(true, Tone::Normal, blocks);
    let picked = i.options["value"].as_str().unwrap_or("");
    let (first, page) = (click.arg(0), click.number(0));
    let mut effect = Effect::None;
    // 弹窗和它的按钮不是一个编号，免得把点按钮当成交了弹窗。
    let form = matches!(
        click.verb,
        "card-save" | "prompt-save" | "reach-hours" | "dm-find"
    );
    if form != (i.kind == 5) {
        return Ok(None);
    }
    let answer = match click.verb {
        "home" => view(panel::home(i, e, ctx, "")?),

        "card" | "card-edit" | "card-save" | "card-undo" | "card-del" | "card-sure" => {
            let own = match Own::find(i, e, ctx)? {
                Ok(own) => own,
                Err(why) => return Ok(Some((reply(why), effect))),
            };
            match click.verb {
                "card" => view(panel::card(i, &own, ctx, "")?),
                "card-edit" => panel::card_form(&own, ctx),
                "card-save" => {
                    // 编辑期间服务器可能加入或退出服务器组，不能把旧服内容写进另一份共用的卡。
                    let same =
                        first.parse() == Ok(own.guild) && click.arg(1).parse() == Ok(own.scope);
                    let notice = if !ctx.open(click.arg(2)) {
                        "⚠️ 没存：编辑框开得太久了，请重新打开。".into()
                    } else if !same {
                        "⚠️ 没存：这张卡的共用范围刚刚变了，请重新打开。".into()
                    } else if let Some(text) = i.options["text"].as_str() {
                        own.save(i, e, ctx, text)?
                    } else {
                        "⚠️ 没有收到内容，人设卡没有改动。".into()
                    };
                    let own = Own {
                        card: own.cards.get(own.scope, user)?,
                        ..own
                    };
                    view(panel::card(i, &own, ctx, &notice)?)
                }
                "card-undo" => {
                    let notice = own.undo(i, ctx)?;
                    let own = Own {
                        card: own.cards.get(own.scope, user)?,
                        ..own
                    };
                    view(panel::card(i, &own, ctx, &notice)?)
                }
                "card-del" => panel::card_sure(&own),
                _ => {
                    let same = first.parse() == Ok(own.scope)
                        && own
                            .card
                            .as_ref()
                            .is_some_and(|c| tag(&c.text) == click.arg(1));
                    let notice = if !same {
                        "⚠️ 没删：人设卡刚刚变过，请看过再删"
                    } else {
                        own.cards.delete(own.scope, user, ctx.now)?;
                        "✅ 人设卡和旧版本都删掉了"
                    };
                    let own = Own {
                        card: own.cards.get(own.scope, user)?,
                        ..own
                    };
                    view(panel::card(i, &own, ctx, notice)?)
                }
            }
        }

        "dm" | "dm-find" => view(panel::servers(i, e, ctx)?),
        "dm-search" => panel::search_form(),
        "dm-set" | "dm-sure" => {
            let target = if click.verb == "dm-sure" {
                first
            } else {
                picked
            };
            let Ok(gid) = target.parse::<u64>() else {
                return Ok(None);
            };
            match switch(i, e, ctx, gid, click.verb == "dm-sure")? {
                Switch::Done(notice) => {
                    effect = Effect::Moved;
                    view(panel::home(i, e, ctx, &notice)?)
                }
                Switch::Ask(name) => panel::switch_sure(gid, &name),
                Switch::Refused(why) => reply(why),
            }
        }
        "prompt" | "prompt-save" => {
            let home = ctx.db.dm_home(user)?.map(|(gid, _)| gid as u64);
            if ctx.guilds.is_none() {
                return Ok(Some((reply(UNSURE), effect)));
            }
            match home.and_then(|gid| Some((gid, ctx.guild(gid)?))) {
                None => view(panel::home(
                    i,
                    e,
                    ctx,
                    "⚠️ 先选好私信用哪个服务器，再来写个人提示词",
                )?),
                Some((gid, name)) if click.verb == "prompt" => {
                    let now = ctx.db.dm_prompt(user, gid as i64)?;
                    panel::prompt_form(gid, name, &now, ctx)
                }
                Some((gid, _)) => {
                    let notice = if !ctx.open(click.arg(1)) {
                        "⚠️ 没存：编辑框开得太久了，请重新打开。".into()
                    } else if first.parse() != Ok(gid) {
                        "⚠️ 没存：私信用的服务器刚刚换了，请重新打开。".into()
                    } else {
                        save_prompt(i, e, ctx, gid)?
                    };
                    view(panel::home(i, e, ctx, &notice)?)
                }
            }
        }

        "reach" => view(panel::reach(i, e, ctx, "")?),
        "reach-set" => match set_reach(i, e, ctx, first)? {
            Some(notice) => view(panel::reach(i, e, ctx, &notice)?),
            None => return Ok(None),
        },
        "reach-ask" => panel::hours_form(ctx.db.dm_reach(user)?.as_ref()),
        "reach-hours" => {
            let notice = set_hours(i, e, ctx)?;
            view(panel::reach(i, e, ctx, &notice)?)
        }
        "news" if matches!(first, "on" | "off") => {
            ctx.db.set_announce_off(user, first == "off")?;
            let notice = if first == "off" {
                "✅ 以后不私信你更新公告了"
            } else {
                "✅ 有更新公告时会私信你一份"
            };
            view(panel::home(i, e, ctx, notice)?)
        }

        "mem" => view(lists::memories(i, e, ctx, page, "")?),
        "mem-pick" => {
            let no = picked.parse().unwrap_or(0);
            view(match lists::memory(i, e, no, page, "")? {
                Some(blocks) => blocks,
                None => lists::memories(i, e, ctx, page, GONE)?,
            })
        }
        "mem-del" | "mem-hide" | "mem-show" | "mem-share" | "mem-keep" => {
            view(change_memory(i, e, ctx, click)?)
        }
        "mem-clear" => match lists::clear_sure(i, e)? {
            Some(sure) => sure,
            None => view(lists::memories(i, e, ctx, 0, "目前没有私信记忆")?),
        },
        "mem-sure" => {
            let notice = if lists::fingerprint(i, e)? == first {
                let n = e.clear_dm_memory(user, ctx.now)?;
                format!("✅ 已清空 {n} 条私信记忆，整理时不会从旧聊天里重新记回来")
            } else {
                "⚠️ 没有清空：私信记忆刚刚变过，请看过再清空".into()
            };
            view(lists::memories(i, e, ctx, 0, &notice)?)
        }

        "rem" => view(lists::reminders(i, ctx, page, "")?),
        "rem-pick" => {
            let no = picked.parse().unwrap_or(0);
            view(match lists::reminder(i, ctx, no, page)? {
                Some(blocks) => blocks,
                None => lists::reminders(i, ctx, page, GONE)?,
            })
        }
        "rem-del" => {
            let no = first.parse().unwrap_or(0);
            let notice = match (e.reminders).cancel(no, ReminderScope::Owner(user), ctx.now)? {
                Some(r) => format!("✅ 已取消：{}", lists::reminder_line(&r, i, ctx)),
                None => "这条已经到点或者取消了".into(),
            };
            view(lists::reminders(i, ctx, click.number(1), &notice)?)
        }

        "wipe" => panel::wipe_sure(ctx),
        "wipe-sure" => {
            let notice = if ctx.open(first) {
                // 还没处理的私信也不要了，不管选没选过服务器。
                effect = Effect::Wiped;
                if let Some(cid) = ctx.dm_channel(i)? {
                    e.reset_channel(cid)?;
                }
                "✅ 私信聊天记录清空了"
            } else {
                "⚠️ 没有清空：确认得太晚了，要清空的话再点一次"
            };
            view(panel::home(i, e, ctx, notice)?)
        }
        _ => return Ok(None),
    };
    Ok(Some((answer, effect)))
}

/// 频道里、私信里那张提醒卡的“设”和“算了”。只认本人，也只认原来的地方。
fn confirm_reminder(
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    accept: bool,
    rid: i64,
) -> Result<Value> {
    if let Some(r) = ctx.db.reminder(rid)?
        && (r.channel_id != i.channel as i64
            || if r.private {
                i.guild.is_some()
            } else {
                i.guild != Some(r.guild_id as u64)
            })
    {
        return Ok(reply("这张提醒卡不属于这里。"));
    }
    let (text, replace) = (e.reminders).decide(rid, i.user as i64, accept, ctx.now)?;
    Ok(reminder_response(&text, replace))
}

/// Some 为完整交互响应。None 是按钮认不出来，多半是旧版本留下的。
pub fn personal(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
) -> Result<Option<(Value, Effect)>> {
    if i.kind == 3
        && let Some((accept, rid)) = parse_button(&i.custom_id)
    {
        let answer = confirm_reminder(i, e, ctx, accept, rid)?;
        return Ok(Some((answer, Effect::None)));
    }
    if let Some(what) = i.custom_id.strip_prefix(PREFIX) {
        let done = act(i, e, ctx, &Click::of(what))?;
        return Ok(Some(done.unwrap_or_else(|| (reply(EXPIRED), Effect::None))));
    }
    if i.command != "ds" {
        return Ok(None);
    }
    let home = panel::home(i, e, ctx, "")?;
    Ok(Some((ui::panel(false, Tone::Normal, home), Effect::None)))
}
