//! 控制服专用命令。公告由 announce 处理，外围路由还会核对控制服务器。
//! 确认按钮只带一次性编号，目标、状态和权限不从客户端传回的字符串恢复。
mod texts;

use super::{
    admin::{TextAccess, text_access},
    commands::{Context, Interaction, choices, reply},
    delivery::reminder_response,
    id,
    incoming::place,
};
use crate::{
    config::{Level, RESET_WORDS, SPECS, Spec, format_value},
    engine::{Engine, budget::Budget},
    models::ChannelPlace,
    render::neutralize,
    settings::{Context as Target, Scope},
    store::{
        Store,
        groups::{self, group_name},
        sync::SyncError,
    },
    textutil::{DISCORD_LIMIT, one_line},
};
use rusqlite::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

type Guilds = BTreeMap<u64, Value>;

fn option<'a>(i: &'a Interaction, key: &str) -> &'a str {
    i.options[key].as_str().unwrap_or_default().trim()
}

fn specs() -> impl Iterator<Item = &'static Spec> {
    [Level::Owner, Level::Admin].into_iter().flat_map(|level| {
        SPECS
            .iter()
            .filter(move |s| s.level == level && !matches!(s.key, "persona" | "bubble"))
    })
}

fn guild_name(guilds: &Guilds, gid: i64) -> String {
    guilds
        .get(&(gid as u64))
        .and_then(|v| v["name"].as_str())
        .map_or_else(
            || gid.to_string(),
            |s| format!("{}（{gid}）", neutralize(&one_line(s, 64))),
        )
}

fn guild_list(guilds: &Guilds, ids: &[i64]) -> String {
    ids.iter()
        .map(|&gid| guild_name(guilds, gid))
        .collect::<Vec<_>>()
        .join("、")
}

fn available(guilds: &Guilds, gid: u64) -> bool {
    guilds
        .get(&gid)
        .is_some_and(|g| id(&g["id"]) == Some(gid) && g["unavailable"] != true)
}

fn set(i: &Interaction, e: &mut Engine<'_>, ctx: &Context<'_>, guilds: &Guilds) -> Result<Value> {
    let key = option(i, "参数");
    let Some(s) = specs().find(|s| s.key == key || s.label == key) else {
        return Ok(reply("没有这个参数，请从列表中选择。"));
    };
    let (scope, label) = match option(i, "服务器id") {
        "" => (Scope::Global, "全局默认".to_string()),
        raw => {
            let Some(gid) = id(&json!(raw)) else {
                return Ok(reply("服务器 ID 应该是一串数字。"));
            };
            if !available(guilds, gid) {
                return Ok(reply("这个服务器不可用，未修改任何设置。"));
            }
            if s.key == "global_daily_budget_usd" {
                return Ok(reply("全局预算只对所有服务器生效，请留空服务器 ID。"));
            }
            (Scope::Guild(gid), guild_name(guilds, gid as i64))
        }
    };
    let raw = option(i, "值");
    let change = if RESET_WORDS.contains(&raw) {
        e.settings
            .unset(scope, s.key)
            .map(|_| "已恢复默认值".to_string())
    } else {
        e.settings
            .set(scope, s.key, &json!(raw))
            .map(|value| format!("= {}\n{}", format_value(s, &value), s.help))
    };
    let result = match change {
        Ok(desc) => {
            e.refresh_privacy(ctx.now)?;
            format!("{label}「{}」{desc}", s.label)
        }
        Err(err) => format!("未修改参数。{err}"),
    };
    Ok(reply(result))
}

fn overview(
    e: &Engine<'_>,
    ctx: &Context<'_>,
    guilds: &Guilds,
    page: Option<usize>,
) -> Result<Value> {
    let day = Budget::new(ctx.db, ctx.cfg)?.day(ctx.now)?;
    let spend = ctx.db.spend_by_guild(&day)?;
    let limit = |key, guild_id| {
        e.settings
            .get(
                key,
                Target {
                    guild_id,
                    ..Default::default()
                },
            )
            .and_then(Value::as_f64)
            .unwrap_or_default()
    };
    let mut header = format!(
        "**{day} 花费总览**　合计 ${:.4}，全局上限 ${}",
        spend.values().sum::<f64>(),
        limit("global_daily_budget_usd", None)
    );
    if e.paused(ctx.now) {
        header.push_str("\n⚠️ DeepSeek 调用暂停中（余额不足或 key 无效，详见日志）");
    }
    // 每页都保留合计和警告，给页码留出余量。服务器名可能含有占两个 UTF-16 单元的表情。
    let budget = DISCORD_LIMIT - header.encode_utf16().count() - 48;
    let mut left = budget;
    let mut pages = vec![header.clone()];
    let cost = |gid: &u64| spend.get(&(*gid as i64)).copied().unwrap_or_default();
    let mut order: Vec<_> = guilds.keys().copied().collect();
    order.sort_by(|a, b| cost(b).total_cmp(&cost(a)));
    for gid in order {
        let stats = ctx.db.day_stats(&day, Some(gid as i64), None)?;
        let hit = stats
            .hit_rate
            .map(|p| format!(" · 命中率 {:.0}%", p * 100.))
            .unwrap_or_default();
        let group = ctx
            .db
            .group_of(gid as i64)?
            .map(|g| format!(" · {}", group_name(g)))
            .unwrap_or_default();
        let row = format!(
            "\n{}　${:.4} / ${} · 调用 {} 次{}{hit}{group}",
            guild_name(guilds, gid as i64),
            cost(&gid),
            limit("daily_budget_usd", Some(gid)),
            stats.calls,
            super::commands::estimate_note(stats.estimates)
        );
        let size = row.encode_utf16().count();
        if size > left {
            pages.push(header.clone());
            left = budget;
        }
        pages.last_mut().unwrap().push_str(&row);
        left -= size;
    }
    let count = pages.len();
    let index = page.unwrap_or_default().min(count - 1);
    let text = &mut pages[index];
    if count > 1 {
        text.push_str(&format!("\n第 {} / {count} 页", index + 1));
    }
    let mut response = reminder_response(text, page.is_some());
    if count > 1 {
        let next = (index + 1) % count;
        response["data"]["components"] = json!([{"type":1,"components":[{
            "type":2,"style":2,"label":if next == 0 {"回到首页"} else {"下一页"},
            "custom_id":format!("p8owner:overview:{next}")
        }]}]);
    }
    Ok(response)
}

fn channels(guilds: &Guilds) -> impl Iterator<Item = (u64, &Value, &Value)> {
    guilds.values().flat_map(|g| {
        g["channels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(move |ch| {
                if !matches!(ch["type"].as_u64(), Some(0 | 5)) {
                    return None;
                }
                Some((id(&ch["id"])?, g, ch))
            })
    })
}

fn locate(guilds: &Guilds, cid: u64) -> Option<ChannelPlace> {
    let (_, g, ch) = channels(guilds).find(|&(c, _, _)| c == cid)?;
    place(g, ch)
}

fn enabled(e: &Engine<'_>, cid: u64, p: &ChannelPlace) -> bool {
    let target = Target {
        guild_id: Some(p.guild_id),
        channel_id: Some(cid),
        category_id: p.category_id,
        parent_id: None,
    };
    e.settings.get("enabled", target).and_then(Value::as_bool) == Some(true)
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum NoticeStatus {
    Missing,
    NotPublic,
    Disabled,
    Public(Option<TextAccess>),
}

impl NoticeStatus {
    fn check(e: &Engine<'_>, guilds: &Guilds, cid: u64) -> Self {
        let Some((_, guild, ch)) = channels(guilds).find(|&(id, _, _)| id == cid) else {
            return Self::Missing;
        };
        let Some(p) = place(guild, ch) else {
            return Self::Missing;
        };
        if !p.public {
            Self::NotPublic
        } else if !enabled(e, cid, &p) {
            Self::Disabled
        } else {
            Self::Public(text_access(guild, ch))
        }
    }

    fn skip_reason(self) -> Option<&'static str> {
        match self {
            Self::Missing => Some("找不到该文字频道或服务器不可用"),
            Self::NotPublic => Some("频道不再公开、标为成人内容或暂时不可用"),
            Self::Disabled => Some("那里没开“允许回应”"),
            Self::Public(Some(TextAccess::Hidden)) => Some("bot 没有查看频道的权限"),
            Self::Public(Some(TextAccess::ReadOnly)) => Some("bot 只能查看，不能发送消息"),
            // 快照缺少角色信息时仍尝试投递，实际结果由 Discord 回执确认。
            Self::Public(Some(TextAccess::ReadWrite) | None) => None,
        }
    }
}

/// 同一份清单用于预览、确认时的状态复核和通知分发。名称必须在断开之前取得。
#[derive(PartialEq)]
struct NoticeTarget {
    cid: u64,
    label: String,
    status: NoticeStatus,
}

/// 保留操作说明和完整的频道提示。长名单放不下时明确告知省略数量。
pub(super) fn with_warnings(mut body: String, warnings: Vec<String>) -> String {
    if warnings.is_empty() {
        return body;
    }
    let body_size = body.encode_utf16().count();
    let mut room = DISCORD_LIMIT - body_size.min(900);
    let mut notes = String::new();
    for (index, warning) in warnings.iter().enumerate() {
        let size = warning.encode_utf16().count() + 1;
        let remaining = warnings.len() - index;
        // 剩下不止一条时，给可能的省略提示留空间。
        if size > room || (remaining > 1 && size + 64 > room) {
            notes.push_str(&format!(
                "\n⚠️ 另有 {remaining} 条频道提示未显示，请逐一核对其余频道的通知情况。"
            ));
            break;
        }
        notes.push('\n');
        notes.push_str(warning);
        room -= size;
    }
    let limit = DISCORD_LIMIT - notes.encode_utf16().count();
    if body_size > limit {
        let mut used = 0;
        for (i, c) in body.char_indices() {
            used += c.len_utf16();
            if used >= limit {
                body.truncate(i);
                body.push('…');
                break;
            }
        }
    }
    body + &notes
}

fn join<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join("、")
}

/// 「服务器」#频道。找不到、变成私密的用连的时候记下的名字：私密频道现在叫什么，别的服务器的人不该知道。
fn notice_label(guilds: &Guilds, db: &Store, cid: u64) -> Result<String> {
    let saved = db.sync_place(cid as i64)?;
    let place = locate(guilds, cid);
    let guild = place
        .as_ref()
        .map(|p| p.guild_id)
        .or_else(|| saved.as_ref().map(|(g, _)| *g as u64));
    let name = match (&place, saved) {
        (Some(p), None) => p.name.clone(),
        (Some(p), Some(_)) if p.public => p.name.clone(),
        (_, Some((_, name))) => name,
        (None, None) => cid.to_string(),
    };
    let server = guild
        .and_then(|g| guilds.get(&g))
        .and_then(|g| g["name"].as_str())
        .map_or_else(|| "别的服务器".to_owned(), |s| one_line(s, 60));
    Ok(format!(
        "「{}」#{}",
        neutralize(&server),
        neutralize(&one_line(&name, 60))
    ))
}

fn linked_notices(members: &[(u64, String)], joined: &[u64]) -> Vec<(u64, String)> {
    let others = |cid: u64| {
        join(
            (members.iter())
                .filter(|(id, _)| *id != cid)
                .map(|(_, n)| n.as_str()),
        )
    };
    let new = join(
        (members.iter())
            .filter(|(id, _)| joined.contains(id))
            .map(|(_, n)| n.as_str()),
    );
    let all = join(members.iter().map(|(_, n)| n.as_str()));
    members
        .iter()
        .map(|(cid, _)| {
            let text = if !joined.contains(cid) {
                format!("📡 {new}也连进来了：现在{all}共用一份聊天记录。这里之前共用的记录（连同更早的摘要），那边以后也看得到。")
            } else if joined.len() < members.len() {
                format!("📡 bot 主人把这个频道加进了连通组（{}）：之后这里说的话，bot 记在和那几个频道共用的聊天记录里，那几个频道之前共用的记录它也知道（它在哪个频道就只在那里说话）。连通之前这里的聊天不会给那边看，私信里的事也不会带过来。", others(*cid))
            } else {
                format!("📡 bot 主人把这个频道和{}连通了：之后这几个频道里说的话，bot 记在同一份聊天记录里，在哪个频道它都知道别的频道在聊什么（它在哪个频道就只在那里说话）。连通之前这里的聊天不会给那边看，私信里的事也不会带过来。", others(*cid))
            };
            (*cid, text)
        })
        .collect()
}

/// 只剩一个频道时整组散掉，那一个也算断开了。
fn unlinked_notices(members: &[(u64, String)], gone: u64) -> Vec<(u64, String)> {
    let rest = members.len() > 2;
    let name = |cid: u64| {
        (members.iter())
            .find(|(id, _)| *id == cid)
            .map_or("", |(_, n)| n.as_str())
    };
    members
        .iter()
        .map(|(cid, _)| {
            let text = if *cid != gone && rest {
                format!("📡 {}断开了连通，之后不再和这里共用聊天记录（它连通期间说过的，这里还记得）。", name(gone))
            } else {
                let others = join(
                    (members.iter())
                        .filter(|(id, _)| id != cid)
                        .map(|(_, n)| n.as_str()),
                );
                let tail = if rest {
                    "，还连着的频道也还记得：要让它们也忘掉，在这里打开 /dsadmin，点「清空记忆」"
                } else {
                    ""
                };
                format!("📡 这个频道和{others}不再连通了：之后各记各的（连通期间这边说过的，这里还记得{tail}）。")
            };
            (*cid, text)
        })
        .collect()
}

fn resolve(guilds: &Guilds, raw: &str) -> Result<u64, String> {
    let text = raw
        .strip_prefix("<#")
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw);
    if let Some(cid) = id(&json!(text)) {
        return Ok(cid);
    }
    let want = raw.to_lowercase();
    let mut matches = channels(guilds).filter_map(|(cid, g, ch)| {
        let n = ch["name"].as_str()?.to_lowercase();
        let server = g["name"].as_str()?.to_lowercase();
        (want.trim_start_matches('#').trim() == n
            || want == format!("{server} · #{n}")
            || want == format!("{server} #{n}")
            || want == format!("{server} {n}"))
        .then_some(cid)
    });
    let cid = matches
        .next()
        .ok_or("没有找到这个文字频道，请从列表中选择。")?;
    if matches.next().is_some() {
        return Err("有多个同名频道，请从列表中选择。".into());
    }
    Ok(cid)
}

fn autocomplete(i: &Interaction, db: &Store, guilds: &Guilds) -> Result<Value> {
    let filter = option(i, i.focus.as_deref().unwrap_or_default()).to_lowercase();
    if i.path == "设置" {
        return Ok(choices(
            specs()
                .filter(|s| {
                    [s.key, s.label, s.help]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&filter))
                })
                .map(|s| json!({"name":s.label,"value":s.key}))
                .collect(),
        ));
    }
    let mut labels = BTreeMap::new();
    if i.path.starts_with("服务器组 ") {
        for &gid in guilds.keys() {
            labels.insert(gid, guild_name(guilds, gid as i64));
        }
        for (group, members) in db.groups()? {
            for gid in members {
                let label = labels.entry(gid as u64).or_insert_with(|| gid.to_string());
                label.push_str(&format!(" · {}", group_name(group)));
            }
        }
    } else if i.path.starts_with("chatsync ") {
        for (cid, g, ch) in channels(guilds) {
            let label = format!(
                "{} · #{}",
                g["name"].as_str().unwrap_or_default(),
                ch["name"].as_str().unwrap_or_default()
            );
            labels.insert(cid, label);
        }
        for (sync, members) in db.syncs()? {
            for cid in members {
                let label = labels
                    .entry(cid as u64)
                    .or_insert_with(|| format!("频道 {cid}（已暂停）"));
                label.push_str(&format!(" · 连通{}", group_name(sync)));
            }
        }
    }
    let mut sorted: Vec<_> = labels
        .into_iter()
        .filter(|(id, s)| s.to_lowercase().contains(&filter) || id.to_string().contains(&filter))
        .collect();
    sorted.sort_by_cached_key(|(_, s)| s.to_lowercase());
    Ok(choices(
        sorted
            .into_iter()
            .take(25)
            .map(|(id, name)| json!({"name":name,"value":id.to_string()}))
            .collect(),
    ))
}

fn list(e: &Engine<'_>, ctx: &Context<'_>, guilds: &Guilds, sync: bool) -> Result<Value> {
    Ok(reply(if sync {
        texts::syncs(ctx, guilds)?
    } else {
        texts::groups(e, ctx, guilds)?
    }))
}

#[derive(Clone, Copy)]
enum Action {
    Delete(i64),
    Join(i64, i64),
    Leave(i64),
    Connect(u64, u64),
    Disconnect(u64),
}

#[derive(PartialEq)]
struct Preview {
    text: String,
    state: Value,
    targets: Vec<NoticeTarget>,
}

fn database(_: rusqlite::Error) -> String {
    "无法读取当前状态。".into()
}

impl Action {
    fn parse(i: &Interaction, guilds: &Guilds) -> Result<Self, String> {
        let number = |key| {
            id(&json!(option(i, key)))
                .map(|id| id as i64)
                .ok_or_else(|| format!("{key} 应该是有效的数字 ID。"))
        };
        let channel = |key| resolve(guilds, option(i, key));
        Ok(match i.path.as_str() {
            "删除人设卡" => Self::Delete(number("用户id")?),
            "服务器组 连起来" => Self::Join(number("服务器")?, number("连到")?),
            "服务器组 退出" => Self::Leave(number("服务器")?),
            "chatsync 连通" => Self::Connect(channel("频道")?, channel("连到")?),
            "chatsync 断开" => Self::Disconnect(channel("频道")?),
            _ => return Err("没有这个主人命令。".into()),
        })
    }

    // 只保留计划和元数据。确认前再计算一次，避免将旧授权用于新的成员范围。
    fn preview(
        self,
        e: &Engine<'_>,
        ctx: &Context<'_>,
        guilds: &Guilds,
    ) -> Result<Preview, String> {
        let db = ctx.db;
        let stores = || e.cards.zip(e.memory).ok_or("未启用人设卡和记忆库。");
        let mut channels = vec![];
        let (text, state) = match self {
            Self::Delete(uid) => {
                // 只统计数量和最后一次变更，命令不读取人设卡和私信记忆的正文。
                let (cards, memory) = stores()?;
                let card_stats: (u64, Option<f64>, u64, Option<i64>) = cards
                    .connection()
                    .query_row(
                        "SELECT COUNT(*),MAX(updated_at),
                     (SELECT COUNT(*) FROM card_versions WHERE user_id=?1),
                     (SELECT MAX(id) FROM card_versions WHERE user_id=?1)
                     FROM cards WHERE user_id=?1",
                        [uid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(database)?;
                let notes: (u64, Option<f64>) = memory
                    .connection()
                    .query_row(
                        "SELECT COUNT(*),MAX(updated_at) FROM dm_memories WHERE user_id=?",
                        [uid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(database)?;
                (
                    format!(
                        "永久删除用户 {uid} 在所有服务器的 {} 张人设卡、{} 个旧版本和 {} 条私信记忆？此操作不可撤销。",
                        card_stats.0, card_stats.2, notes.0
                    ),
                    json!([uid, card_stats, notes]),
                )
            }
            Self::Join(a, b) => {
                let (cards, memory) = stores()?;
                if [a, b].iter().any(|g| !available(guilds, *g as u64)) {
                    return Err("只能连接当前可用的服务器。".into());
                }
                let plan = groups::plan_link(db, cards, memory, a, b).map_err(|e| e.to_string())?;
                if plan.members.iter().any(|g| !available(guilds, *g as u64)) {
                    return Err("该组有不可用的服务器，请先检查服务器组。".into());
                }
                let text = texts::join(&plan, ctx.cfg, guilds);
                (text, json!(plan))
            }
            Self::Leave(gid) => {
                let (cards, memory) = stores()?;
                let plan =
                    groups::plan_unlink(db, cards, memory, gid).map_err(|e| e.to_string())?;
                let text = texts::leave(&plan, gid, ctx.cfg, guilds);
                (text, json!(plan))
            }
            Self::Connect(a, b) => {
                if a == b {
                    return Err(SyncError::SameChannel.to_string());
                }
                let left = db.sync_of(a as i64).map_err(database)?;
                let right = db.sync_of(b as i64).map_err(database)?;
                if let (Some(x), Some(y)) = (left, right) {
                    return Err(if x == y {
                        SyncError::AlreadyLinked
                    } else {
                        SyncError::DifferentGroups
                    }
                    .to_string());
                }
                if let Some(sync) = left.or(right) {
                    channels.extend(
                        db.sync_members(sync)
                            .map_err(database)?
                            .into_iter()
                            .map(|v| v as u64),
                    );
                }
                let members = channels.clone();
                let mut places = vec![];
                for cid in [a, b] {
                    if !channels.contains(&cid) {
                        channels.push(cid);
                    }
                }
                for &cid in &channels {
                    if let Some(why) = texts::blocked(db, guilds, cid).map_err(database)? {
                        return Err(why);
                    }
                    let p = locate(guilds, cid)
                        .filter(|p| p.public)
                        .ok_or_else(|| SyncError::Unavailable.to_string())?;
                    places.push(p);
                }
                let text = texts::connect(e, ctx, guilds, [a, b], left.or(right), &members)
                    .map_err(database)?;
                (text, json!([left, right, places]))
            }
            Self::Disconnect(cid) => {
                let key = db
                    .sync_of(cid as i64)
                    .map_err(database)?
                    .ok_or_else(|| SyncError::NotLinked.to_string())?;
                channels = db
                    .sync_members(key)
                    .map_err(database)?
                    .into_iter()
                    .map(|v| v as u64)
                    .collect();
                let text = texts::disconnect(db, guilds, cid, key, &channels).map_err(database)?;
                (text, json!(key))
            }
        };
        let mut targets = Vec::new();
        for cid in channels {
            targets.push(NoticeTarget {
                cid,
                label: notice_label(guilds, db, cid).map_err(database)?,
                status: NoticeStatus::check(e, guilds, cid),
            });
        }
        let warnings = texts::preview_notices(&targets, matches!(self, Self::Connect(..)));
        Ok(Preview {
            text: with_warnings(text, warnings),
            state,
            targets,
        })
    }
}

struct Pending {
    action: Action,
    user: u64,
    guild: Option<u64>,
    channel: u64,
    expires: f64,
    preview: Preview,
}

#[derive(Default)]
pub struct Owner {
    pending: HashMap<u64, Pending>,
    notices: Vec<(u64, String, String)>,
}

impl Owner {
    /// 连通、断开以后要在各频道发的说明：频道、它的名字、内容。
    pub fn take_notices(&mut self) -> Vec<(u64, String, String)> {
        std::mem::take(&mut self.notices)
    }

    pub fn handle(
        &mut self,
        i: &Interaction,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        guilds: &Guilds,
    ) -> Result<Value> {
        if ctx.owner != Some(i.user)
            || i.user == 0
            || i.guild.is_none()
            || i.kind != 3 && i.command != "dsowner"
        {
            return Ok(if i.kind == 4 {
                choices(vec![])
            } else {
                reply("仅限 Bot 主人在控制服务器使用。")
            });
        }
        self.pending.retain(|_, p| p.expires > ctx.now);
        match i.kind {
            4 => return autocomplete(i, ctx.db, guilds),
            3 => {
                // 翻页只传页码，权限已重新核对，用量和暂停状态也要重新查。
                if let Some(page) = i
                    .custom_id
                    .strip_prefix("p8owner:overview:")
                    .and_then(|s| s.parse().ok())
                {
                    return overview(e, ctx, guilds, Some(page));
                }
                return self.confirm(i, e, ctx, guilds);
            }
            2 => {}
            _ => return Ok(reply("无效的交互。")),
        }
        match i.path.as_str() {
            "设置" => return set(i, e, ctx, guilds),
            "总览" => return overview(e, ctx, guilds, None),
            "服务器组 查看" | "chatsync 查看" => {
                return list(e, ctx, guilds, i.path.starts_with("chatsync"));
            }
            _ => {}
        }
        let action = match Action::parse(i, guilds) {
            Ok(a) => a,
            Err(msg) => return Ok(reply(msg)),
        };
        e.refresh_privacy(ctx.now)?;
        let preview = match action.preview(e, ctx, guilds) {
            Ok(p) => p,
            Err(msg) => return Ok(reply(msg)),
        };
        if self.pending.len() >= 32 {
            return Ok(reply("待确认的操作过多，请先取消旧操作。"));
        }
        let mut response = reply(&preview.text);
        let token = rand::random::<u64>();
        response["data"]["components"] = json!([{"type":1,"components":[
            {"type":2,"style":4,"label":"确认","custom_id":format!("p8owner:yes:{token}")},
            {"type":2,"style":2,"label":"取消","custom_id":format!("p8owner:no:{token}")}
        ]}]);
        self.pending.insert(
            token,
            Pending {
                action,
                user: i.user,
                guild: i.guild,
                channel: i.channel,
                expires: ctx.now + 120.,
                preview,
            },
        );
        Ok(response)
    }

    /// 频道里正说着话，这会儿不能换记录。按钮留着，说完再点一次就行。
    fn later(&mut self, token: u64, mut pending: Pending, targets: Vec<NoticeTarget>) -> Value {
        pending.preview.targets = targets;
        self.pending.insert(token, pending);
        reply("频道里有一轮对话还没说完，这次没改。过几秒再点一次“确认”。")
    }

    fn confirm(
        &mut self,
        i: &Interaction,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        guilds: &Guilds,
    ) -> Result<Value> {
        let Some((op, token)) = i
            .custom_id
            .strip_prefix("p8owner:")
            .and_then(|s| s.split_once(':'))
            .and_then(|(op, s)| Some((op, s.parse::<u64>().ok()?)))
        else {
            return Ok(reply("未知的确认请求。"));
        };
        if !matches!(op, "yes" | "no")
            || !self
                .pending
                .get(&token)
                .is_some_and(|p| p.user == i.user && p.guild == i.guild && p.channel == i.channel)
        {
            return Ok(reply("请求已失效，请重新执行命令。"));
        }
        let mut pending = self.pending.remove(&token).expect("checked");
        let update = |msg: &str| reminder_response(msg, true);
        if op == "no" {
            return Ok(update("已取消。"));
        }
        e.refresh_privacy(ctx.now)?;
        if pending.action.preview(e, ctx, guilds).as_ref() != Ok(&pending.preview) {
            return Ok(update("状态或权限已变化，请重新执行命令。"));
        }
        // 断开以后就查不到了：名字、原来有谁先记下。
        let targets = std::mem::take(&mut pending.preview.targets);
        let before: Vec<_> = targets.iter().map(|t| (t.cid, t.label.clone())).collect();
        let mut notices = Vec::new();
        let msg = match pending.action {
            Action::Delete(uid) => {
                let Some(cards) = e.cards else {
                    return Ok(update("未启用人设卡。"));
                };
                let (count, versions) = cards.delete_user(uid, ctx.now)?;
                let notes = e.clear_dm_memory(uid, ctx.now)?;
                format!(
                    "已删除用户 {uid} 的 {count} 张人设卡、{versions} 个旧版本和 {notes} 条私信记忆。\n之后整理聊天时，也不会拿删掉之前的聊天把它们重新写回来。"
                )
            }
            Action::Join(a, b) => match e.link_guilds(a, b, ctx.now) {
                Ok(done) => texts::joined(&done, ctx.cfg, guilds),
                Err(err) => err.to_string(),
            },
            Action::Leave(gid) => match e.unlink_guild(gid, ctx.now) {
                Ok(done) => texts::left(&done, ctx.cfg, guilds),
                Err(err) => err.to_string(),
            },
            Action::Connect(a, b) => {
                for cid in targets.iter().map(|t| t.cid) {
                    let Some(p) = locate(guilds, cid).filter(|p| p.public) else {
                        return Ok(update("频道不再公开。"));
                    };
                    let label = guilds
                        .get(&p.guild_id)
                        .and_then(|g| g["name"].as_str())
                        .unwrap_or_default();
                    e.set_place(cid, p, label)?;
                }
                let mut joined = Vec::new();
                for cid in [a, b] {
                    if ctx.db.sync_of(cid as i64)?.is_none() {
                        joined.push(cid);
                    }
                }
                match e.link_channels(a, b, ctx.now) {
                    Ok(group) => {
                        let members = ctx.db.sync_members(group)?;
                        let mut names = Vec::new();
                        for &id in &members {
                            names.push((id as u64, notice_label(guilds, ctx.db, id as u64)?));
                        }
                        notices = linked_notices(&names, &joined);
                        format!(
                            "已经连通：连通{} 现在有 {}。",
                            group_name(group),
                            join(names.iter().map(|(_, n)| n.as_str()))
                        )
                    }
                    Err(SyncError::Busy) => return Ok(self.later(token, pending, targets)),
                    Err(err) => return Ok(update(&err.to_string())),
                }
            }
            Action::Disconnect(cid) => {
                let stale = ctx.db.stale_syncs()?;
                match e.unlink_channel(cid, ctx.now) {
                    Ok((group, left, rest)) => {
                        notices = unlinked_notices(&before, cid);
                        texts::disconnected(&before, cid, group, (&left, &rest), &stale)
                    }
                    Err(SyncError::Busy) => return Ok(self.later(token, pending, targets)),
                    Err(err) => return Ok(update(&err.to_string())),
                }
            }
        };
        crate::info!("bot 主人的操作：{}", one_line(&msg, 300));
        // 说明要写清楚和谁共用。只发到现在仍然公开、允许回应的频道，别的地方请主人自己去说。
        let mut warnings = Vec::new();
        for (cid, notice) in notices {
            let Some(target) = targets.iter().find(|t| t.cid == cid) else {
                warnings.push(format!("⚠️ 频道 {cid} 不在确认清单里，没发说明。"));
                continue;
            };
            if let Some(reason) = target.status.skip_reason() {
                warnings.push(format!(
                    "⚠️ 在{}没发说明（{reason}）。请手动告知频道成员。",
                    target.label
                ));
            } else {
                self.notices.push((cid, target.label.clone(), notice));
            }
        }
        Ok(update(&with_warnings(msg, warnings)))
    }
}
