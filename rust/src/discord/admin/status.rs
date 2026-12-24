//! /dsadmin 状态 的全文，以及改设置以后多说的几句。内容和 Python 版一致。
use super::{Context, Interaction, Level, Room, Scope, reply, show};
use crate::{
    config::{self, BUBBLE_LEVELS, Interval, LEVEL_LABELS, PRESETS, check_range, level_of},
    engine::{Engine, budget::Budget, status::Status},
    render::now_text,
    store::cards::SHARED,
    textutil::one_line,
};
use rusqlite::Result;
use serde_json::Value;

/// 服务器名、频道名是外面来的：转义 Markdown，拆开 @，不让它们改版式或提醒人。
fn safe(text: &str) -> String {
    let mut out = String::new();
    for c in one_line(text, 60).chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']' | '<'
        ) {
            out.push('\\');
        }
        out.push(c);
        if c == '@' {
            out.push('\u{200b}');
        }
    }
    out
}

fn server(e: &Engine<'_>, guild: i64) -> String {
    match e.guild_names.get(&guild) {
        Some(name) => format!("「{}」", safe(name)),
        None => format!("「{guild}」（bot 已经不在那里了）"),
    }
}

/// 连通的频道现在是私密的就用连的时候记下的名字：私密频道现在叫什么，别的服务器的人不该知道。
fn channel(e: &Engine<'_>, ctx: &Context<'_>, id: i64) -> Result<String> {
    let saved = ctx.db.sync_place(id)?;
    let name = match (e.places.get(&(id as u64)), &saved) {
        (Some((place, _)), _) if place.public => place.name.clone(),
        (_, Some((_, name))) => name.clone(),
        _ => return Ok(format!("<#{id}>")),
    };
    let guild = saved.map_or_else(
        || e.places.get(&(id as u64)).map_or(0, |(p, _)| p.guild_id as i64),
        |(guild, _)| guild,
    );
    Ok(format!("{}#{}", server(e, guild), safe(&name)))
}

fn ago(seconds: Option<f64>) -> String {
    match seconds {
        None => "还没说过".into(),
        Some(s) if s < 60. => format!("{s:.0} 秒前"),
        Some(s) if s < 3600. => format!("{:.0} 分钟前", s / 60.),
        Some(s) => format!("{:.1} 小时前", s / 3600.),
    }
}

fn times(low: usize, high: usize) -> String {
    if low == high {
        format!("{low} 次")
    } else {
        format!("{low}～{high} 次")
    }
}

fn on(e: &Engine<'_>, room: Room, key: &str) -> bool {
    e.settings.get(key, room).and_then(Value::as_bool) == Some(true)
}
fn number(e: &Engine<'_>, room: Room, key: &str) -> f64 {
    e.settings
        .get(key, room)
        .and_then(Value::as_f64)
        .unwrap_or_default()
}
fn switch(on: bool) -> &'static str {
    if on { "开" } else { "关" }
}

fn pace(e: &Engine<'_>, room: Room, s: &Status) -> String {
    let (low, high) = check_range(number(e, room, "check_minutes") as usize);
    let follow = if on(e, room, "follow") {
        "聊起来就跟着"
    } else {
        "不跟着聊"
    };
    let text = format!("主动的节奏：平时每 {low}～{high} 分钟看一眼，{follow}");
    if !on(e, room, "proactive") {
        return text + "（主动发言没开，现在用不上）";
    }
    if s.following {
        return text
            + " · 现在：正跟着这里的聊天（5 分钟没人说话、或者连着 3 次没话说就回到平时）";
    }
    match s.next_check_in {
        None => text + " · 现在：有人说话就看一眼",
        Some(wait) if wait > 0. => {
            text + &format!(
                " · 现在：约 {} 分钟后看下一眼",
                (wait / 60.).round().max(1.)
            )
        }
        Some(_) => text + " · 现在：该看一眼了（有人说话就看）",
    }
}

fn level(e: &Engine<'_>, channel: u64) -> &'static str {
    e.settings
        .overrides(Scope::Channel(channel))
        .get("bubble")
        .and_then(|v| level_of(v).ok())
        .unwrap_or("off")
}

pub(super) fn bubble(e: &Engine<'_>, ctx: &Context<'_>, channel: u64, s: &Status) -> String {
    let level = level(e, channel);
    let Some(&(_, interval)) = BUBBLE_LEVELS.iter().find(|(code, _)| *code == level) else {
        return "冒泡：关（`/dsadmin 设置 参数:冒泡 值:低/中/高` 在这个频道打开）".into();
    };
    let (low, high, least, most): Interval = interval;
    let ec = &ctx.cfg.engine;
    let label = (LEVEL_LABELS.iter()).find(|(code, _)| *code == level);
    let text = format!(
        "冒泡：{} · 安静 {low}～{high} 小时以后冒一次，只在 {}～{} 点，每天最多 {}",
        label.map_or(level, |(_, name)| name),
        ec.bubble_from_hour,
        ec.bubble_until_hour,
        times(least, most)
    );
    let Some(now) = &s.bubble else {
        return text + " · 有人说过话以后开始算";
    };
    let text = text + &format!(" · 今天 {} / {} 次", now.today, now.limit);
    if now.waiting {
        return text + " · 上次冒的还没人理：等有人说话再冒";
    }
    match now.due_in {
        None => text,
        Some(wait) if wait <= 0. => {
            text + " · 该冒了（夜里、今天冒够了、超了预算时会往后等）"
        }
        Some(wait) => {
            text + &format!(
                " · 一直没人说话的话，约 {} 分钟后",
                (wait / 60.).round().max(1.)
            )
        }
    }
}

/// 能不能看别的频道、自己的内容会不会分享出去、现在和哪些频道互通。
pub(super) fn share(e: &Engine<'_>, ctx: &Context<'_>, room: Room) -> Result<String> {
    let from = e.settings.source("share_memory", room);
    let (Some(cid), Some(gid)) = (room.channel_id, room.guild_id) else {
        return Ok(String::new());
    };
    if !on(e, room, "share_memory") {
        return Ok(format!("记忆共享：关（来自{from}）"));
    }
    let public = e.places.get(&cid).map(|(p, _)| p.public);
    let out = if e.shares_out(cid) {
        "这里的内容也会分享给别的共享频道"
    } else if public == Some(false) {
        "🔒 这是私密频道，这里的内容不会分享出去（要分享就在这里单独执行 `/dsadmin 设置 参数:记忆共享 值:开`）"
    } else {
        "这里的内容不会分享出去"
    };
    let names = if foreign(e, ctx, cid, gid)? {
        "无（这个频道和别的服务器的频道连通了：别的频道的记录这里不翻，别处的近况也不带进来）"
            .into()
    } else {
        let all = e
            .shared_sources(gid, cid)?
            .into_iter()
            .take(15)
            .map(|c| {
                let guild = e.places.get(&c).map_or(gid, |(p, _)| p.guild_id);
                if guild == gid {
                    format!("<#{c}>")
                } else {
                    format!("<#{c}>{}", server(e, guild as i64))
                }
            })
            .collect::<Vec<_>>();
        if all.is_empty() {
            "暂时没有（别的频道开了共享、并且跟它聊过之后才会出现）".into()
        } else {
            all.join("、")
        }
    };
    Ok(format!(
        "记忆共享：开（来自{from}）· {out}\n能翻记录的频道：{names}"
    ))
}

fn foreign(e: &Engine<'_>, ctx: &Context<'_>, channel: u64, guild: u64) -> Result<bool> {
    let Some(sync) = ctx.db.sync_of(channel as i64)? else {
        return Ok(false);
    };
    let scope = ctx.db.memory_scope(guild as i64)?;
    for member in ctx.db.sync_members(sync)? {
        let home = match e.places.get(&(member as u64)) {
            Some((place, _)) => Some(place.guild_id as i64),
            None => ctx.db.sync_place(member)?.map(|(guild, _)| guild),
        };
        if let Some(home) = home
            && ctx.db.memory_scope(home)? != scope
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn announcements(ctx: &Context<'_>, guild: i64) -> Result<String> {
    Ok(match ctx.db.announce_channel(guild)? {
        None => "更新公告：不收（没设公告频道。想收 bot 主人发的更新公告，用 `/dsadmin 公告频道 设为`）".into(),
        Some(id) => format!(
            "更新公告：发到 <#{id}>（`/dsadmin 公告频道 设为` 换一个，`取消` 就不再收）"
        ),
    })
}

/// 改完设置以后多说的几句。value 是新的值，恢复默认时是 None。
pub(super) fn notes(
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    room: Room,
    key: &str,
    value: Option<&Value>,
    scope: Scope,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if key == "proactive" && value == Some(&Value::Bool(true)) && !on(e, room, "enabled") {
        out.push(
            "⚠️ 但这个频道不在允许的区域，它不会说话。先用 `/dsadmin 区域 允许`。".to_owned(),
        );
    }
    if key == "share_memory" {
        out.push(share(e, ctx, room)?);
        if value == Some(&Value::Bool(true)) && !matches!(scope, Scope::Channel(_)) {
            out.push(
                "（私密频道就算在这个范围里也不会把内容分享出去，除非在那个频道里单独开。）"
                    .into(),
            );
        }
    }
    if key == "bubble"
        && let Some(cid) = room.channel_id
    {
        let s = e.status(room, ctx.now)?;
        out.push(bubble(e, ctx, cid, &s));
        if value.is_some_and(|v| v != "off") {
            out.push("它会从这里的聊天里看大家对什么感兴趣，去搜最近的新鲜事（多半是 X 上的）；`/dsadmin 兴趣 查看` 能看到、能加、能删。只对这个频道生效。".into());
        }
    }
    Ok(out)
}

/// 频道的兴趣，附上怎么来的、搜过几次。
pub(super) fn interests(e: &Engine<'_>, ctx: &Context<'_>, channel: u64) -> Result<Vec<String>> {
    let rows = ctx.db.interests(channel as i64)?;
    let mut lines = vec!["它冒泡时拿这些话题去搜最近的新鲜事。".to_owned()];
    for (kind, label) in [
        ("manual", "管理员添加"),
        ("auto", "自动"),
        ("blocked", "已屏蔽"),
    ] {
        let names = rows
            .iter()
            .filter(|(_, k, _, _)| k == kind)
            .map(|(topic, _, _, uses)| {
                let used = if *uses > 0 && kind != "blocked" {
                    format!("（搜过 {uses} 次）")
                } else {
                    String::new()
                };
                safe(topic) + &used
            })
            .collect::<Vec<_>>();
        if !names.is_empty() {
            lines.push(format!("{label}：{}", names.join("、")));
        }
    }
    if rows.is_empty() {
        lines.push("还没有。打开冒泡以后，这里聊上几句、停下来一阵，它会把看出来的大家感兴趣的话题记在这里，冒泡时拿去搜。也可以用 `/dsadmin 兴趣 添加` 自己加。".into());
    }
    if level(e, channel) == "off" {
        lines.push(
            "⚠️ 这个频道没开冒泡：`/dsadmin 设置 参数:冒泡 值:中` 打开（低 / 中 / 高）".into(),
        );
    }
    Ok(lines)
}

pub(super) fn panel(
    i: &Interaction,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    room: Room,
) -> Result<Value> {
    let (Some(gid), cid) = (i.guild, i.channel) else {
        return Ok(reply("找不到这个服务器。"));
    };
    let s = e.status(room, ctx.now)?;
    let e = &*e;
    let guild = gid as i64;
    let day = Budget::new(ctx.db, ctx.cfg)?.day(ctx.now)?;
    let here = ctx.db.day_stats(&day, None, Some(cid as i64))?;
    let total = ctx.db.day_stats(&day, Some(guild), None)?;
    let spent = ctx.db.spend_by_guild(&day)?.get(&guild).copied().unwrap_or(0.);
    let used = |kind| ctx.db.count_usage(&day, guild, kind);
    let enabled = |key| on(e, room, key);
    let n = |key| number(e, room, key);
    let from = |key| e.settings.source(key, room);
    let text = |key| show(e, room, key);
    let root = Room {
        guild_id: Some(gid),
        ..Default::default()
    };

    let tz = &ctx.cfg.bot.timezone;
    let mut lines = vec![format!("**<#{cid}> 的状态**")];
    if let Ok(now) = now_text(ctx.now, tz) {
        lines.push(format!("现在：{now}（时区 {tz}，在 config.toml 的 timezone 改；它看到的时间就是这个）"));
    }
    if !enabled("enabled") {
        lines.push(format!(
            "🚫 这里不在允许的区域（来自{}），它不会看也不会回这里的消息",
            from("enabled")
        ));
    }
    let preset = PRESETS
        .iter()
        .find(|(_, minutes, follow)| {
            n("check_minutes") == *minutes as f64 && enabled("follow") == *follow
        })
        .map_or("自定义", |(name, _, _)| name);
    lines.push(format!(
        "主动发言：{}（来自{}）· 档位：{preset}",
        switch(enabled("proactive")),
        from("proactive")
    ));
    lines.push(pace(e, room, &s));
    lines.push(format!(
        "平时看一眼时：冷场 {}s · 最长等待 {}s · 每人每分钟点名 ≤ {} 次",
        n("quiet_seconds"),
        n("max_wait_seconds"),
        n("mention_rate_limit")
    ));
    let aliases = (e.settings.get("aliases", room))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    lines.push(format!(
        "别名：{} · 人设：{}",
        aliases.unwrap_or("（无）"),
        text("persona")
    ));
    lines.push(format!(
        "待处理消息 {} 条 · 上次发言：{}",
        s.pending,
        ago(s.last_speak_ago)
    ));
    lines.push(bubble(e, ctx, cid, &s));
    lines.push(share(e, ctx, room)?);

    if s.can_search {
        let mut line = format!(
            "联网搜索：开 · 今天本服务器已搜 {} / {} 次",
            used("search")?,
            n("daily_search_limit")
        );
        if enabled("proactive_search") {
            let cap = n("daily_proactive_search_limit");
            let cap = if cap > 0. {
                format!(" / {cap} 次")
            } else {
                " 次（不限）".into()
            };
            line.push_str(&format!(
                " · 主动搜索：开（没人叫它时也能搜），今天 {}{cap}",
                used("autosearch")?
            ));
        } else {
            line.push_str(" · 主动搜索：关");
        }
        lines.push(line);
    } else {
        lines.push("联网搜索：关".into());
    }
    let mut links = match s.links_mode {
        "all" => "读链接：开（推文走 FxTwitter，网页由 DeepSeek 读，Tavily 备用）",
        "x" => "读链接：只读推文（别的网站只看 Discord 的预览）",
        _ => "读链接：关",
    }
    .to_owned();
    if s.links_mode != "off" {
        links.push_str(&format!(" · 今天本服务器打开了 {} 个", used("link")?));
        links.push_str(if enabled("proactive_links") {
            " · 主动读链接：开（没人叫它时也会打开）"
        } else {
            " · 主动读链接：关"
        });
    }
    lines.push(links);
    if enabled("images") {
        let (own, shared) = s.memes;
        let found = if s.can_find_images {
            format!(
                "上网找图：今天本服务器 {} / {} 次",
                used("image")?,
                n("daily_image_limit")
            )
        } else {
            "上网找图：关（没填 TAVILY_API_KEY，或者每日找图上限是 0）".into()
        };
        lines.push(format!(
            "发图：开 · 表情包库 {} 张（本服务器 {own}、通用 {shared}）· {found}",
            own + shared
        ));
    } else {
        lines.push(format!("发图：关（来自{}）", from("images")));
    }

    let group = match ctx.db.group_of(guild)? {
        Some(group) => ctx.db.group_members(group)?,
        None => vec![],
    };
    let others: Vec<_> = (group.iter().filter(|&&g| g != guild))
        .map(|&g| server(e, g))
        .collect();
    let one_card = e.cards.map(|c| c.shared()).transpose()?.unwrap_or(false);
    if !others.is_empty() {
        let what = if one_card {
            "长期记忆共用"
        } else {
            "人设卡、长期记忆共用"
        };
        lines.push(format!(
            "服务器组（Beta）：和{}连成了一组（{what}；开了记忆共享的频道能互相翻记录）",
            others.join("、")
        ));
    }
    if let Some(sync) = ctx.db.sync_of(cid as i64)? {
        let mut linked = Vec::new();
        for id in ctx.db.sync_members(sync)? {
            if id != cid as i64 {
                linked.push(channel(e, ctx, id)?);
            }
        }
        lines.push(format!("📡 连通（Beta）：这个频道和{}共用一份聊天记录（bot 主人连的；它在哪个频道就只在那里说话；私信里聊的、私信记忆都不带进来）", linked.join("、")));
        if foreign(e, ctx, cid, gid)? {
            let cards = if one_card {
                "人设卡照常附（所有服务器共用一张）"
            } else {
                "人设卡不附、也不在这里改（各服务器分开）"
            };
            lines.push(format!("和别的服务器的频道连通：别的频道的记录不翻、别处的近况不带，@ 人只认在这里说过话的，{cards}"));
        }
        if s.sync_paused {
            lines.push("⚠️ 这个频道现在不是公开频道：连通暂停，它不看这里的消息（请 bot 主人断开连通，或者把频道改回公开）".into());
        }
    }
    let scope = ctx.db.memory_scope(guild)?;
    let cards_on = enabled("cards") && e.cards.is_some();
    match e.cards.filter(|_| cards_on) {
        Some(cards) if one_card => lines.push(format!(
            "人设卡：开 · 所有服务器共用，每人一张，一共 {} 张（群友用 /ds-rp 管自己的卡）",
            cards.count(SHARED)?
        )),
        Some(cards) => lines.push(format!(
            "人设卡：开 · 这个服务器{}有 {} 张（群友用 /ds-rp 管自己的卡）",
            if others.is_empty() { "" } else { "组" },
            cards.count(scope)?
        )),
        None => lines.push(format!("人设卡：关（来自{}）", from("cards"))),
    }
    let memory_on = enabled("long_memory") && e.memory.is_some();
    match e.memory.filter(|_| memory_on) {
        Some(memory) => lines.push(format!(
            "长期记忆：开 · {} / {} 条{}（/dsadmin 长期记忆 查看）",
            memory.count(scope)?,
            ctx.cfg.engine.memory_max_entries,
            if others.is_empty() {
                ""
            } else {
                "（组里共用）"
            }
        )),
        None => lines.push(format!("长期记忆：关（来自{}）", from("long_memory"))),
    }
    if (cards_on || memory_on) && !s.review_here {
        lines.push("🔒 私密频道：这里聊的不会被自动整理进人设卡和长期记忆（有人明确叫它记住的除外）".into());
    }
    if enabled("images") && s.media_blocked_for > 0. {
        lines.push(format!("⚠️ 这里最近连着发不出图（多半是 bot 没有“附加文件”权限），约 {} 分钟内先不发图，之后自动再试", (s.media_blocked_for / 60.).round().max(1.)));
    }
    lines.push(if on(e, root, "dm") {
        format!("私信：开（成员可以私信它，用这里的人设和记忆；私信里聊的可能被记进来、在他叫它的频道里被提起；也算进本服务器的预算，每人每天 ≤ ${}）", n("dm_daily_budget_usd"))
    } else {
        "私信：关".into()
    });
    lines.push(if on(e, root, "dm_memory") {
        "私信记忆：开（私信挂在这里的人，私信里聊的记进他自己的私信记忆；他在这里叫它时带上不敏感的那些）".into()
    } else {
        "私信记忆：关".into()
    });
    lines.push(if on(e, root, "cross_server") {
        "跨服务器：开（和别的也开了的服务器之间，同一个人最近跟它聊的、私信记忆里不敏感的会跟着他走）".into()
    } else {
        "跨服务器：关".into()
    });
    lines.push(announcements(ctx, guild)?);
    lines.push(match &s.music {
        Some(playing) => format!(
            "点歌：开（/ds-music）{}",
            playing
                .as_ref()
                .map(|p| format!(" · 现在{}", safe(p)))
                .unwrap_or_default()
        ),
        None => "点歌：没启用".into(),
    });
    // 上面没单独说到的参数，免得改了却看不到。
    let rest = config::SPECS
        .iter()
        .filter(|spec| spec.level == Level::Admin)
        .filter(|spec| {
            matches!(
                spec.key,
                "vision" | "files" | "reminders" | "mention_thinking" | "proactive_thinking"
            )
        })
        .map(|spec| format!("{} {}", spec.label, text(spec.key)))
        .collect::<Vec<_>>();
    if !rest.is_empty() {
        lines.push(format!("别的参数：{}", rest.join(" · ")));
    }
    if !s.last_decision.is_empty() {
        lines.push(format!("上次：{}", safe(&s.last_decision)));
    }
    let count = |key: &str| here.outcomes.get(key).copied().unwrap_or(0);
    let recited = match count("recited") {
        0 => String::new(),
        n => format!("、照念人设卡被拦下 {n}"),
    };
    lines.push(format!(
        "今天本频道：调用 {} 次（说话 {}、表情 {}、沉默 {}、出错 {}{recited}）",
        here.calls,
        count("reply"),
        count("react"),
        count("pass"),
        count("error")
    ));
    let budget = n("daily_budget_usd");
    let hit = (total.hit_rate)
        .map(|rate| format!(" · 缓存命中率 {:.0}%", rate * 100.))
        .unwrap_or_default();
    lines.push(format!(
        "今天本服务器花费：${spent:.4} / ${budget}{hit}{}",
        super::super::commands::estimate_note(
            total.outcomes.get("uncertain").copied().unwrap_or_default()
        )
    ));
    if spent >= budget {
        lines.push("⚠️ 今天已超预算：只回应点名，不主动说话".into());
    }
    if s.paused {
        lines.push("⚠️ DeepSeek 调用暂停中（余额不足或 key 无效，详见日志）".into());
    }
    if s.send_blocked {
        lines.push(
            "⚠️ 最近几轮在这里发不出消息（检查 bot 的发言权限），主动发言暂停 30 分钟".into(),
        );
    }
    Ok(reply(lines.join("\n")))
}
