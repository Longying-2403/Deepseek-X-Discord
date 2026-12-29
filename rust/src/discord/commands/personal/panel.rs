//! /ds 面板的画面：首页、人设卡、私信用哪个服务器、主动私信，还有弹窗和动手前的确认。
use super::{Context, Interaction, Own, dm_open, id, scope};
use crate::{
    config::{LEVEL_LABELS, REACH_LEVELS},
    discord::{
        announce::DM_DAYS,
        commands::estimate_note,
        naming::{safe, times},
        pages::{self, back, head, line, tag},
        ui::{self, Style, Tone},
    },
    engine::{Engine, budget::Budget, memory::card_scope},
    prompts::DM_PROMPT_MAX_CHARS,
    store::preferences::Reach,
    textutil::{discord_safe, one_line},
};
use rusqlite::Result;
use serde_json::Value;

fn button(what: &str, label: &str, style: Style) -> Value {
    ui::button(id(what), label, style)
}

pub(super) fn card_limit(ctx: &Context<'_>) -> usize {
    ctx.cfg.engine.card_max_chars.clamp(1, 4000)
}

/// 这张卡在哪些地方用。
fn shared(scope: i64) -> &'static str {
    match scope {
        0 => "所有服务器共用这一张",
        ..0 => "这个服务器组共用这一张",
        _ => "只在这个服务器用",
    }
}

fn card_line(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Value> {
    let Some(cards) = e.cards else {
        return Ok(ui::text("**人设卡**：没有启用"));
    };
    let user = i.user as i64;
    let home = ctx.db.dm_home(user)?.map(|(gid, _)| gid);
    let Some(guild) = i.guild.map(|gid| gid as i64).or(home) else {
        return Ok(ui::text(
            "**人设卡**：还没有\n-# 先选好私信用哪个服务器，再来写",
        ));
    };
    let scope = card_scope(ctx.db, Some(cards), guild)?;
    let place = match scope {
        1.. if i.guild.is_none() => "私信用的那个服务器里的那张",
        _ => shared(scope),
    };
    let about = format!("它怎么称呼你、你的设定和喜好 · {place}");
    let (now, button) = match cards.get(scope, user)? {
        Some(card) => (
            format!("{} 字", card.text.chars().count()),
            button("card", "查看", Style::Plain),
        ),
        // 删掉过的还能改回上一版，那个按钮在里面一页。
        None if !cards.own_texts(scope, user)?.is_empty() => {
            ("还没有".into(), button("card", "查看", Style::Plain))
        }
        None => ("还没有".into(), button("card-edit", "写一张", Style::Plain)),
    };
    Ok(line("人设卡", &now, &about, button))
}

/// 私信原来用的服务器用不了了：为什么，下次私信会怎样。
fn moved(e: &Engine<'_>, ctx: &Context<'_>, old: i64, recorded: bool) -> String {
    let why = match e.guild_names.get(&old) {
        None => "⚠️ 它已经不在私信原来用的那个服务器里了。".to_owned(),
        Some(name) if !dm_open(e, old as u64) => {
            format!("⚠️ 私信原来用的「{}」现在关掉了私信。", safe(name))
        }
        Some(name) => format!("⚠️ 你已经不在私信原来用的「{}」里了。", safe(name)),
    };
    let next = match ctx.guilds.and_then(<[_]>::first) {
        None => "现在没有别的你和它都在、开着私信的服务器，私信暂时聊不了。".to_owned(),
        Some((_, name)) => format!(
            "下次私信时会改用「{}」{}，也可以现在就自己选。",
            safe(name),
            if recorded {
                "，私信聊天记录会清空"
            } else {
                ""
            }
        ),
    };
    why + &next
}

/// 私信里聊的事可能在哪里被提起。第一次私信、换服务器时也会说。
fn privacy(ctx: &Context<'_>, guild: Option<i64>) -> Result<Vec<&'static str>> {
    let mut all = vec![
        "私信里聊的事可能记进私信用的那个服务器的长期记忆和你的人设卡。标成敏感的私信记忆只在私信里用，其余的在服务器里叫它时也可能被提起，点「私信记忆」可以看、可以改。",
    ];
    if ctx.cfg.bot.shared_cards {
        all.push("你的人设卡由所有服务器共用。");
    }
    if let Some(guild) = guild
        && ctx.db.group_of(guild)?.is_some()
    {
        all.push(
            "那个服务器属于服务器组，组里共用长期记忆：组里别的服务器也可能提起私信里聊过的事。",
        );
    }
    Ok(all)
}

pub(super) fn home(
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let user = i.user as i64;
    let home = ctx.db.dm_home(user)?;
    let mut warnings = Vec::new();
    let mut blocks = vec![
        head(
            "我的设置",
            notice,
            "只有你看得到。点右边的按钮就能改，改完马上生效",
        ),
        card_line(i, e, ctx)?,
    ];

    let place = |now: &str, about: &str, act| {
        line(
            "私信用的服务器",
            now,
            about,
            button("dm", act, Style::Plain),
        )
    };
    blocks.push(match home {
        None => place("还没选", "直接私信它也行，它会挑一个你们都在的", "选一个"),
        Some((gid, cid)) => match (ctx.guild(gid as u64), ctx.guilds) {
            (Some(name), _) => place(
                &format!("「{}」", safe(name)),
                &format!("用它的人设和长期记忆 · {}", spent(i, e, ctx, gid, cid)?),
                "换一个",
            ),
            (None, None) => {
                let name = e.guild_names.get(&gid).map(|s| format!("「{}」", safe(s)));
                place(
                    name.as_deref().unwrap_or("选好了"),
                    "暂时查不到你还在不在那里，过一会儿再打开看看",
                    "换一个",
                )
            }
            (None, Some(_)) => {
                warnings.push(moved(e, ctx, gid, cid.is_some()));
                place("要换一个", "原来那个用不了了", "选一个")
            }
        },
    });

    let reach = ctx.db.dm_reach(user)?;
    let level = reach.as_ref().map_or("off", |r| r.level.as_str());
    let about = match (&reach, often(level)) {
        (Some(r), Some(often)) => format!("你 {often} · {}", window(r)),
        _ => "你一阵子没找它，它会自己来找你说句话".into(),
    };
    blocks.push(line(
        "主动私信",
        level_name(level),
        &about,
        button("reach", "调整", Style::Plain),
    ));
    if reach.is_some() {
        warnings.extend(unreachable(e, home, ctx.guilds.is_some()).map(str::to_owned));
    }

    let off = ctx.db.announce_off(user)?;
    blocks.push(line(
        "更新公告",
        if off { "关" } else { "开" },
        &format!("有新功能时私信你一份，最近 {DM_DAYS} 天私信过它才会收到"),
        if off {
            button("news:on", "打开", Style::Good)
        } else {
            button("news:off", "关掉", Style::Plain)
        },
    ));

    let guild = home.map(|(gid, _)| gid);
    if let Some(gid) = guild {
        let written = !ctx.db.dm_prompt(user, gid)?.is_empty();
        blocks.push(line(
            "个人提示词",
            if written { "写好了" } else { "没写" },
            "补充它在私信里怎么跟你说话，每个服务器各有一份",
            button(
                "prompt",
                if written { "修改" } else { "写一份" },
                Style::Plain,
            ),
        ));
    }
    if !warnings.is_empty() {
        blocks.push(ui::text(warnings.join("\n")));
    }

    blocks.push(ui::rule());
    let count = |name: &str, n: usize| match n {
        0 => name.to_owned(),
        n => format!("{name} {n}"),
    };
    let memories = match e.memory {
        Some(memory) => memory.dm_entries(user)?.len(),
        None => 0,
    };
    let reminders = super::lists::mine(i, ctx)?.len();
    let mut buttons = vec![
        button("mem:0", &count("私信记忆", memories), Style::Plain),
        button("rem:0", &count("提醒", reminders), Style::Plain),
    ];
    if ctx.dm_channel(i)?.is_some() {
        buttons.push(button("wipe", "清空私信记录", Style::Danger));
    }
    blocks.push(ui::row(buttons));
    let small: Vec<_> = (privacy(ctx, guild)?.iter())
        .map(|s| format!("-# {s}"))
        .collect();
    blocks.push(ui::text(small.join("\n")));
    Ok(blocks)
}

/// 今天私信花了多少，每天最多花多少。
fn spent(
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    gid: i64,
    cid: Option<i64>,
) -> Result<String> {
    let day = Budget::new(ctx.db, ctx.cfg)?.day(ctx.now)?;
    let (cost, estimates) = cid
        .map(|id| ctx.db.channel_spending(&day, id))
        .transpose()?
        .unwrap_or_default();
    let limit = e
        .settings
        .get("dm_daily_budget_usd", scope(gid as u64))
        .and_then(Value::as_f64)
        .unwrap_or_default();
    let cap = if ctx.owner == Some(i.user) {
        "，你是主人，没有上限".into()
    } else {
        format!(" / ${limit}")
    };
    Ok(format!(
        "今天私信花了 ${cost:.4}{cap}{}",
        estimate_note(estimates)
    ))
}

pub(super) fn level_name(level: &str) -> &str {
    (LEVEL_LABELS.iter())
        .find(|(code, _)| *code == level)
        .map_or(level, |(_, name)| name)
}

/// 这一档多久来一次。关着的没有。
fn often(level: &str) -> Option<String> {
    let &(_, (low, high, least, most)) = REACH_LEVELS.iter().find(|(code, _)| *code == level)?;
    Some(format!(
        "{low}～{high} 小时没找它就来，一天最多 {}",
        times(least, most)
    ))
}

pub(super) fn window(reach: &Reach) -> String {
    match (reach.from_hour, reach.until_hour) {
        (Some(from), Some(until)) if from != until => {
            let next = if from > until { "第二天" } else { "" };
            format!("只在 {from} 点到{next} {until} 点之间")
        }
        _ => "全天".into(),
    }
}

/// 主动私信开着却发不出去的原因。
fn unreachable(
    e: &Engine<'_>,
    home: Option<(i64, Option<i64>)>,
    sure: bool,
) -> Option<&'static str> {
    match home {
        None | Some((_, None)) => {
            Some("⚠️ 你还没私信过它，主动私信发不出来：先私信它说句话，它才知道往哪发。")
        }
        Some((gid, _)) if sure && !dm_open(e, gid as u64) => {
            Some("⚠️ 私信用的那个服务器关掉了私信，主动私信发不出来：换一个服务器就好。")
        }
        _ => None,
    }
}

pub(super) fn card(
    i: &Interaction,
    own: &Own<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let user = i.user as i64;
    let mut buttons = vec![back(super::PREFIX)];
    let text = match &own.card {
        Some(card) => {
            buttons.push(button("card-edit", "修改", Style::Plain));
            let quote: Vec<_> = (card.text.lines())
                .map(|line| format!("> {}", discord_safe(line)))
                .collect();
            let chars = card.text.chars().count();
            let quote = quote.join("\n");
            let area = shared(own.scope);
            format!("{quote}\n-# {chars} / {} 字 · {area}", card_limit(ctx))
        }
        None => {
            buttons.push(button("card-edit", "写一张", Style::Main));
            "还没有。写上想让它怎么称呼你、你的设定和喜好，它跟你说话时会用上。\n也可以直接跟它说“记住我是……”，它自己也会从聊天里记。".into()
        }
    };
    if own.older(user)? {
        let swap = own.cards.swaps_on_restore(own.scope, user)?;
        let name = if swap {
            "换成合并前的另一张"
        } else {
            "改回上一版"
        };
        buttons.push(button("card-undo", name, Style::Plain));
    }
    if own.card.is_some() {
        buttons.push(button("card-del", "删掉", Style::Danger));
    }
    Ok(vec![
        head(
            "我的人设卡",
            notice,
            "原文只有你看得到。别人问起时，它可能用自己的话大概说说",
        ),
        ui::text(text),
        ui::row(buttons),
    ])
}

pub(super) fn card_form(own: &Own<'_>, ctx: &Context<'_>) -> Value {
    let text = own.card.as_ref().map_or("", |c| c.text.as_str());
    let area = match own.scope {
        1.. => "",
        scope => shared(scope),
    };
    let about = format!(
        "{area}{}清空就是删掉",
        if area.is_empty() { "" } else { "。" }
    );
    ui::form(
        id(&format!(
            "card-save:{}:{}:{}",
            own.guild,
            own.scope,
            ctx.deadline()
        )),
        "我的人设卡",
        vec![ui::field(
            "怎么称呼你、你的设定和喜好",
            &about,
            ui::paragraph("text", text, card_limit(ctx), false),
        )],
    )
}

pub(super) fn card_sure(own: &Own<'_>) -> Value {
    let text = own.card.as_ref().map_or("", |c| c.text.as_str());
    let sure = id(&format!("card-sure:{}:{}", own.scope, tag(text)));
    let area = match own.scope {
        1.. => "",
        0 => "所有服务器共用的就是这一张。",
        _ => "整个服务器组共用的就是这一张。",
    };
    danger(
        "删掉人设卡？",
        &format!("{area}以前的旧版本也会一起删掉，找不回来。"),
        ("card", "‹ 不删，返回"),
        (&sure, "确认删掉"),
    )
}

/// back 只写做什么，sure 是写全的编号。
fn danger(title: &str, text: &str, back: (&str, &str), sure: (&str, &str)) -> Value {
    let blocks = pages::confirm(title, text, (&id(back.0), back.1), sure);
    ui::panel(true, Tone::Danger, blocks)
}

pub(super) fn servers(i: &Interaction, e: &Engine<'_>, ctx: &Context<'_>) -> Result<Vec<Value>> {
    let home = ctx.db.dm_home(i.user as i64)?.map(|(gid, _)| gid as u64);
    let all = ctx.guilds.unwrap_or_default();
    let mut lines = vec![
        match home.and_then(|gid| e.guild_names.get(&(gid as i64))) {
            Some(name) => format!("现在用的是「{}」。", safe(name)),
            None => "还没有选过。".into(),
        },
    ];
    if all.is_empty() {
        lines.push("没有找到能选的服务器：要你和它都在、并且那边开着私信。也可能是一时没查到，过几秒点「刷新」再看看。".into());
    }
    if let Some(gid) = i.guild
        && !dm_open(e, gid)
    {
        lines.push(
            "⚠️ 这个服务器关掉了私信，所以选不了。管理员可以在 `/dsadmin` 里打开「私信」。".into(),
        );
    }
    let mut blocks = vec![
        head(
            "私信用哪个服务器",
            "",
            "它在私信里用那个服务器的人设和长期记忆。换了会清空私信聊天记录",
        ),
        ui::text(lines.join("\n")),
    ];
    let options: Vec<_> = (all.iter().take(ui::OPTIONS))
        .map(|(gid, name)| {
            // 有同名的才写 ID，免得选错。
            let twins = all.iter().filter(|(_, other)| other == name).count();
            let about = if twins > 1 {
                format!("ID {gid}")
            } else {
                String::new()
            };
            let mut item = ui::option(gid.to_string(), &one_line(name, 100), &about);
            item["default"] = (home == Some(*gid)).into();
            item
        })
        .collect();
    if !options.is_empty() {
        blocks.push(ui::select(id("dm-set"), "选一个服务器", options));
    }
    let mut buttons = vec![back(super::PREFIX), button("dm", "刷新", Style::Plain)];
    // 列不下，或者刚按名字找过：再给一次机会写名字。
    if all.len() >= ui::OPTIONS || i.kind == 5 {
        buttons.push(button("dm-search", "按名字找", Style::Plain));
    }
    blocks.push(ui::row(buttons));
    Ok(blocks)
}

pub(super) fn search_form() -> Value {
    ui::form(
        id("dm-find"),
        "按名字找服务器",
        vec![ui::field(
            "服务器的名字",
            "写几个字就行",
            ui::input("text", "", 100, true),
        )],
    )
}

pub(super) fn switch_sure(gid: u64, name: &str) -> Value {
    danger(
        &format!("把私信换到「{}」？", safe(name)),
        "之前的私信聊天记录会清空，找不回来。长期记忆、人设卡和私信记忆都不受影响。",
        ("dm", "‹ 不换，返回"),
        (&id(&format!("dm-sure:{gid}")), "确认换过去"),
    )
}

pub(super) fn wipe_sure(ctx: &Context<'_>) -> Value {
    danger(
        "清空私信记录？",
        "它会忘掉你们在私信里聊过什么，从头开始，找不回来。Discord 上的消息不会删，长期记忆、人设卡、私信记忆和个人提示词也都还在。",
        ("home", "‹ 不清空，返回"),
        (&id(&format!("wipe-sure:{}", ctx.deadline())), "确认清空"),
    )
}

pub(super) fn prompt_form(gid: u64, name: &str, now: &str, ctx: &Context<'_>) -> Value {
    ui::form(
        id(&format!("prompt-save:{gid}:{}", ctx.deadline())),
        &format!("个人提示词 · {}", one_line(name, 18)),
        vec![ui::field(
            "你希望它在私信里怎么跟你说话",
            "补充服务器的人设，只影响你自己的私信，每个服务器各有一份。清空就是不要了",
            ui::paragraph("text", now, DM_PROMPT_MAX_CHARS, false),
        )],
    )
}

pub(super) fn reach(
    i: &Interaction,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let user = i.user as i64;
    let reach = ctx.db.dm_reach(user)?;
    let level = reach.as_ref().map_or("off", |r| r.level.as_str());
    let mut lines = vec![match &reach {
        Some(r) => format!("现在：**{}**，{}", level_name(level), window(r)),
        None => "现在：**关**".into(),
    }];
    lines.extend(REACH_LEVELS.iter().map(|(code, _)| {
        let often = often(code).unwrap_or_default();
        format!("-# {}：{often}", level_name(code))
    }));
    lines.push(format!(
        "连着 {} 次你都没回，它就先停下，等你说话了再继续。",
        ctx.cfg.engine.reach_max_unanswered.max(1)
    ));
    lines.push("说什么由它自己定：问候、接着你们聊过的事问一句，有时去搜一条你感兴趣的新鲜事（话题是从你们的私信里看出来的，只拿公开的兴趣去搜，不拿你的私事）。每发一次算一次花费，算进你今天的私信额度。".into());
    if reach.is_some() {
        let home = ctx.db.dm_home(user)?;
        lines.extend(unreachable(e, home, true).map(str::to_owned));
    }
    let levels = (LEVEL_LABELS.iter())
        .map(|&(code, name)| {
            let style = if code == level {
                Style::Main
            } else {
                Style::Plain
            };
            button(&format!("reach-set:{code}"), name, style)
        })
        .collect();
    let mut buttons = vec![back(super::PREFIX)];
    if reach.is_some() {
        buttons.push(button("reach-ask", "改时段", Style::Plain));
    }
    Ok(vec![
        head(
            "主动私信",
            notice,
            "你一阵子没找它，它会自己来找你说句话。只管你自己的",
        ),
        ui::text(lines.join("\n")),
        ui::row(levels),
        ui::row(buttons),
    ])
}

pub(super) fn hours_form(reach: Option<&Reach>) -> Value {
    let hours = |key: &str, now: Option<i64>| {
        let options = (0..24)
            .map(|h| {
                let mut item = ui::option(h.to_string(), &format!("{h} 点"), "");
                item["default"] = (h == now.unwrap_or(0)).into();
                item
            })
            .collect();
        ui::pick(key, "选一个钟点", options)
    };
    ui::form(
        id("reach-hours"),
        "只在这段时间里来找你",
        vec![
            ui::field(
                "从几点",
                "两个选成一样就是全天",
                hours("from", reach.and_then(|r| r.from_hour)),
            ),
            ui::field(
                "到几点",
                "可以跨夜，比如 22 点到 2 点",
                hours("until", reach.and_then(|r| r.until_hour)),
            ),
        ],
    )
}
