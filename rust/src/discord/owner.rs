//! 主人面板。只有主人能在控制服务器里用，外围路由还会再核对一次。写公告、发公告在 runtime 里。
//! 要紧的操作先给看会怎样，再点一次才办：确认按钮只带编号，目标、状态和权限到时候重新核对。
mod panel;
mod texts;

use super::{
    admin::{TextAccess, text_access},
    commands::{Context, Interaction, reply},
    id,
    incoming::place,
    pages::Click,
    ui::{self, Tone},
};
use crate::{
    config::{Level, RESET_WORDS, SPECS, Spec},
    engine::Engine,
    models::ChannelPlace,
    render::neutralize,
    settings::Context as Target,
    store::{
        Store,
        groups::{self, group_name},
        sync::SyncError,
    },
    textutil::{DISCORD_LIMIT, discord_safe, one_line},
};
use panel::At;
use rusqlite::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

type Guilds = BTreeMap<u64, Value>;

const EXPIRED: &str = "这个按钮已经失效了，请重新输入 `/dsowner`。";
const CONFIRM_SECONDS: f64 = 120.;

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

/// 改一项设置，返回写在面板上的话。
fn change(
    at: &At<'_>,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    spec: &Spec,
    raw: &str,
) -> Result<String> {
    let reset = raw == "-" || RESET_WORDS.contains(&raw);
    let saved = if reset {
        e.settings.unset(at.scope(), spec.key)
    } else {
        let done = e.settings.set(at.scope(), spec.key, &json!(raw));
        done.map(|_| ())
    };
    if let Err(why) = saved {
        return Ok(format!("⚠️ 没改：{}", discord_safe(&why)));
    }
    e.refresh_privacy(ctx.now)?;
    let room = Target {
        guild_id: at.guild,
        ..Default::default()
    };
    let now = discord_safe(&panel::show(e, room, spec));
    let place = discord_safe(&at.place());
    let how = if reset {
        "不单独设了，现在是"
    } else {
        "改成了"
    };
    Ok(format!("✅ {place}：「{}」{how}「{now}」", spec.label))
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

/// 要再点一次才办的事。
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
    /// 确认页的标题、办完或者取消以后回到哪一页、确认按钮上的字。
    fn page(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Delete(_) => ("删除人设卡", "home", "确认删除"),
            Self::Join(..) => ("连成服务器组", "groups", "确认连起来"),
            Self::Leave(_) => ("退出服务器组", "groups", "确认退出"),
            Self::Connect(..) => ("连通频道", "links", "确认连通"),
            Self::Disconnect(_) => ("断开连通", "links", "确认断开"),
        }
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
        if ctx.owner != Some(i.user) || i.user == 0 || i.guild.is_none() {
            return Ok(reply("仅限 Bot 主人在控制服务器使用。"));
        }
        self.pending.retain(|_, p| p.expires > ctx.now);
        let whole = At {
            guilds,
            guild: None,
        };
        if i.kind == 2 {
            let blocks = panel::home(&whole, e, ctx, "")?;
            return Ok(ui::panel(false, Tone::Normal, blocks));
        }
        let Some((code, click)) = panel::click(&i.custom_id) else {
            return Ok(reply(EXPIRED));
        };
        let Some(at) = At::new(guilds, code) else {
            return Ok(view(panel::home(&whole, e, ctx, UNSEEN)?));
        };
        let answer = if i.kind == 5 {
            self.submit(i, &click, &at, e, ctx)?
        } else {
            self.press(i, &click, &at, e, ctx)?
        };
        Ok(answer.unwrap_or_else(|| reply(EXPIRED)))
    }

    /// 点了按钮、选了选单。认不出来的返回 None。
    fn press(
        &mut self,
        i: &Interaction,
        click: &Click<'_>,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
    ) -> Result<Option<Value>> {
        let picked = i.options["value"].as_str().unwrap_or("");
        let chosen: u64 = picked.parse().unwrap_or(0);
        let (page, first) = (click.number(0), click.arg(1).parse().unwrap_or(0));
        Ok(Some(match click.verb {
            "home" => view(panel::home(at, e, ctx, "")?),
            "go" | "cost-pick" => match At::new(at.guilds, picked) {
                Some(at) => view(panel::home(&at, e, ctx, "")?),
                None => view(panel::home(at, e, ctx, UNSEEN)?),
            },
            "cost" => view(panel::costs(at, e, ctx, page)?),
            "mine" | "more" => return Ok(panel::item(at, e, picked, "").map(view)),
            "ask" => return Ok(panel::ask(at, e, click.arg(0))),
            "put" => {
                let (spec, raw) = (panel::find(at, click.arg(0)), click.arg(1));
                let Some(spec) = spec.filter(|_| !raw.is_empty()) else {
                    return Ok(None);
                };
                let notice = change(at, e, ctx, spec, raw)?;
                return Ok(panel::item(at, e, spec.key, &notice).map(view));
            }
            "news" => view(panel::news(at)),

            "groups" => view(panel::groups(at, e, ctx, "")?),
            "join" => view(panel::join(at, ctx, page, first)?),
            "join-pick" if first == 0 => view(panel::join(at, ctx, 0, chosen)?),
            "join-pick" => {
                let action = Action::Join(first as i64, chosen as i64);
                self.propose(i, at, e, ctx, action)?
            }
            "leave" => view(panel::leave(at, ctx, page)?),
            "leave-pick" => self.propose(i, at, e, ctx, Action::Leave(chosen as i64))?,

            "links" => view(panel::links(at, ctx, "")?),
            "side" => view(panel::side(at, ctx, page, first)?),
            "side-pick" => view(panel::room(at, ctx, 0, chosen, first)?),
            "room" | "room-pick" => {
                // first 在这里是频道所在的服务器，前面选好的频道再往后一位。
                let other = click.arg(2).parse().unwrap_or(0);
                match (click.verb, other) {
                    ("room", _) => view(panel::room(at, ctx, page, first, other)?),
                    (_, 0) => view(panel::side(at, ctx, 0, chosen)?),
                    _ => self.propose(i, at, e, ctx, Action::Connect(other, chosen))?,
                }
            }
            "unlink" => view(panel::unlink(at, ctx, page)?),
            "unlink-pick" => self.propose(i, at, e, ctx, Action::Disconnect(chosen))?,

            "card" => panel::card_form(at),
            "yes" => self.confirm(i, click.arg(0), at, e, ctx)?,
            _ => return Ok(None),
        }))
    }

    /// 交了弹窗。
    fn submit(
        &mut self,
        i: &Interaction,
        click: &Click<'_>,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
    ) -> Result<Option<Value>> {
        let given = |key: &str| i.options[key].as_str().map(str::trim);
        match click.verb {
            "fill" => {
                let (Some(spec), Some(raw)) = (panel::find(at, click.arg(0)), given("text")) else {
                    return Ok(None);
                };
                let notice = change(at, e, ctx, spec, raw)?;
                Ok(panel::item(at, e, spec.key, &notice).map(view))
            }
            "card-who" => {
                let user = given("user").and_then(|s| id(&json!(s)));
                Ok(Some(match user {
                    Some(user) => self.propose(i, at, e, ctx, Action::Delete(user as i64))?,
                    None => {
                        let notice = "⚠️ 没有删：用户 ID 是一串数字。";
                        view(panel::home(at, e, ctx, notice)?)
                    }
                }))
            }
            _ => Ok(None),
        }
    }

    /// 先写清楚会怎样，等着再点一次。办不了的话说原因。
    fn propose(
        &mut self,
        i: &Interaction,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
        action: Action,
    ) -> Result<Value> {
        e.refresh_privacy(ctx.now)?;
        let preview = match action.preview(e, ctx, at.guilds) {
            Ok(preview) => preview,
            Err(why) => return after(at, e, ctx, action, &format!("⚠️ {why}")),
        };
        let page = panel::sure(at, action.page(), &preview.text, i.id);
        self.pending.insert(
            i.id,
            Pending {
                action,
                user: i.user,
                guild: i.guild,
                channel: i.channel,
                expires: ctx.now + CONFIRM_SECONDS,
                preview,
            },
        );
        Ok(page)
    }

    /// 频道里正说着话，这会儿不能换记录。按钮留着，说完再点一次就行。
    fn later(
        &mut self,
        at: &At<'_>,
        key: u64,
        mut pending: Pending,
        targets: Vec<NoticeTarget>,
    ) -> Value {
        const BUSY: &str = "⚠️ 频道里有一轮对话还没说完，这次没改。过几秒再点一次确认。";
        let text = format!("{BUSY}\n\n{}", pending.preview.text);
        let page = panel::sure(at, pending.action.page(), &text, key);
        pending.preview.targets = targets;
        self.pending.insert(key, pending);
        page
    }

    fn confirm(
        &mut self,
        i: &Interaction,
        key: &str,
        at: &At<'_>,
        e: &mut Engine<'_>,
        ctx: &Context<'_>,
    ) -> Result<Value> {
        let guilds = at.guilds;
        let key = key.parse().unwrap_or(0);
        let mine = (self.pending.get(&key))
            .is_some_and(|p| (p.user, p.guild, p.channel) == (i.user, i.guild, i.channel));
        let Some(mut pending) = mine.then(|| self.pending.remove(&key)).flatten() else {
            let notice = "⚠️ 没有动：超过 2 分钟没确认，或者已经点过一次了。要做的话重新选一次。";
            return Ok(view(panel::home(at, e, ctx, notice)?));
        };
        let action = pending.action;
        e.refresh_privacy(ctx.now)?;
        if action.preview(e, ctx, guilds).as_ref() != Ok(&pending.preview) {
            let notice = "⚠️ 没有动：状态或权限刚刚变过，请重新选一次。";
            return after(at, e, ctx, action, notice);
        }
        // 断开以后就查不到了：名字、原来有谁先记下。
        let targets = std::mem::take(&mut pending.preview.targets);
        let before: Vec<_> = targets.iter().map(|t| (t.cid, t.label.clone())).collect();
        let mut notices = Vec::new();
        let msg = match action {
            Action::Delete(uid) => {
                let Some(cards) = e.cards else {
                    return after(at, e, ctx, action, "⚠️ 未启用人设卡。");
                };
                let (count, versions) = cards.delete_user(uid, ctx.now)?;
                let notes = e.clear_dm_memory(uid, ctx.now)?;
                format!(
                    "已删除用户 {uid} 的 {count} 张人设卡、{versions} 个旧版本和 {notes} 条私信记忆。\n之后整理聊天时，也不会拿删掉之前的聊天把它们重新写回来。"
                )
            }
            Action::Join(a, b) => match e.link_guilds(a, b, ctx.now) {
                Ok(done) => texts::joined(&done, ctx.cfg, guilds),
                Err(err) => return after(at, e, ctx, action, &format!("⚠️ {err}")),
            },
            Action::Leave(gid) => match e.unlink_guild(gid, ctx.now) {
                Ok(done) => texts::left(&done, ctx.cfg, guilds),
                Err(err) => return after(at, e, ctx, action, &format!("⚠️ {err}")),
            },
            Action::Connect(a, b) => {
                for cid in targets.iter().map(|t| t.cid) {
                    let Some(p) = locate(guilds, cid).filter(|p| p.public) else {
                        return after(at, e, ctx, action, "⚠️ 没有连：频道不再公开。");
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
                    Err(SyncError::Busy) => return Ok(self.later(at, key, pending, targets)),
                    Err(err) => return after(at, e, ctx, action, &format!("⚠️ {err}")),
                }
            }
            Action::Disconnect(cid) => {
                let stale = ctx.db.stale_syncs()?;
                match e.unlink_channel(cid, ctx.now) {
                    Ok((group, left, rest)) => {
                        notices = unlinked_notices(&before, cid);
                        texts::disconnected(&before, cid, group, (&left, &rest), &stale)
                    }
                    Err(SyncError::Busy) => return Ok(self.later(at, key, pending, targets)),
                    Err(err) => return after(at, e, ctx, action, &format!("⚠️ {err}")),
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
        let done = with_warnings(format!("✅ {msg}"), warnings);
        after(at, e, ctx, action, &done)
    }
}

const UNSEEN: &str = "⚠️ 那个服务器现在看不到了，这里是全局默认。";

fn view(blocks: Vec<Value>) -> Value {
    ui::panel(true, Tone::Normal, blocks)
}

/// 办完、没办成以后回到它原来那一页，结果写在标题下面。
fn after(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    action: Action,
    notice: &str,
) -> Result<Value> {
    Ok(view(match action.page().1 {
        "groups" => panel::groups(at, e, ctx, notice)?,
        "links" => panel::links(at, ctx, notice)?,
        _ => panel::home(at, e, ctx, notice)?,
    }))
}
