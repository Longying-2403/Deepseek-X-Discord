//! 连组、退组、连通、断开：办之前说清楚会怎样，办完说结果。和 Python 版说的一样。
use super::{
    Guilds, NoticeStatus, NoticeTarget, TextAccess, guild_list, guild_name, locate, notice_label,
};
use crate::{
    config::AppConfig,
    discord::commands::Context,
    engine::Engine,
    settings::Context as Target,
    store::{
        Store,
        groups::{self, LinkPlan, Linked, UnlinkPlan, Unlinked, group_name},
    },
};
use rusqlite::Result;
use serde_json::Value;
use std::collections::BTreeSet;

/// 所有服务器共用一张人设卡时，服务器组只共用长期记忆。
fn what(cfg: &AppConfig) -> &'static str {
    if cfg.bot.shared_cards {
        "长期记忆"
    } else {
        "人设卡和长期记忆"
    }
}

pub(super) fn groups(e: &Engine<'_>, ctx: &Context<'_>, guilds: &Guilds) -> Result<String> {
    let (shared, what) = (ctx.cfg.bot.shared_cards, what(ctx.cfg));
    let all = ctx.db.groups()?;
    let mut lines = Vec::new();
    if all.is_empty() {
        lines.push(format!("还没有服务器组（Beta 功能）。用 `/dsowner 服务器组 连起来 服务器:… 连到:…` 把两个服务器连起来：之后它们共用{what}，开了记忆共享的频道能互相翻记录。"));
    } else {
        lines.push("**服务器组**（Beta）".to_owned());
        for (group, members) in all {
            let notes = e.memory.map_or(Ok(0), |m| m.count(group))?;
            let counts = if shared {
                format!("共用长期记忆 {notes} 条")
            } else {
                let cards = e.cards.map_or(Ok(0), |c| c.count(group))?;
                format!("共用人设卡 {cards} 张、长期记忆 {notes} 条")
            };
            let names = guild_list(guilds, &members);
            lines.push(format!("{}：{names} · {counts}", group_name(group)));
        }
        lines.push(format!(
            "退出用 `/dsowner 服务器组 退出 服务器:…`（那个服务器会带走一份组里的{what}）。"
        ));
    }
    if shared {
        lines.push("人设卡是所有服务器共用的（config.toml 里 [bot] shared_cards = true）：连组、退组都不动人设卡。".into());
    }
    if let Some((cards, memory)) = e.cards.zip(e.memory) {
        for (group, (cards, notes)) in groups::leftovers(ctx.db, cards, memory)? {
            lines.push(format!(
                "⚠️ {} 已经不在了，cards.sqlite3 / memory.sqlite3 里却还有它的 {cards} 个人的人设卡、{notes} 条长期记忆，现在没有服务器在用（没删）。多半是只还原了其中一两个文件的备份：data/ 里三个 sqlite3 文件要用同一时刻的备份一起还原。",
                group_name(group)
            ));
        }
    }
    Ok(lines.join("\n"))
}

pub(super) fn syncs(ctx: &Context<'_>, guilds: &Guilds) -> Result<String> {
    let all = ctx.db.syncs()?;
    if all.is_empty() {
        return Ok("还没有连通的频道（Beta 功能）。用 `/dsowner chatsync 连通 频道:… 连到:…` 把两个频道连通：之后它们共用一份聊天记录，在哪个频道叫它都知道别的频道在聊什么（它在哪个频道就只在那里说话）。".into());
    }
    let mut lines = vec!["**连通的频道**（Beta）".to_owned()];
    for (sync, members) in all {
        let mut names = Vec::new();
        for cid in members {
            let mut name = notice_label(guilds, ctx.db, cid as u64)?;
            if !locate(guilds, cid as u64).is_some_and(|p| p.public) {
                name.push_str("（⚠️ 现在不是公开频道：连通暂停）");
            }
            names.push(name);
        }
        lines.push(format!("连通{}：{}", group_name(sync), names.join("、")));
    }
    lines.push("加一个频道进去：`/dsowner chatsync 连通 频道:… 连到:（组里的任意一个）`；断开：`/dsowner chatsync 断开 频道:…`。".into());
    Ok(lines.join("\n"))
}

pub(super) fn join(plan: &LinkPlan, cfg: &AppConfig, guilds: &Guilds) -> String {
    let (joining, what) = (guild_name(guilds, plan.joining), what(cfg));
    let (total, limit) = (plan.memory_total, cfg.engine.memory_max_entries);
    let (mut lines, winner) = match plan.group_id {
        None => {
            let base = guild_name(guilds, plan.base);
            let first = format!("把{joining}和{base}连成一组？");
            (vec![first, format!("- 组里先用{base}现在的{what}。")], base)
        }
        Some(group) => {
            let members = guild_list(guilds, &plan.members);
            let first = format!("把{joining}加进{}（{members}）？", group_name(group));
            (vec![first], "组里".to_owned())
        }
    };
    lines.push(format!("- 连起来以后当成一个服务器来记：共用一份{what}；开了记忆共享的频道也能翻组里别的服务器的记录（私密频道照样不外传）。"));
    if cfg.bot.shared_cards {
        lines.push("- 人设卡本来就是所有服务器共用的（config.toml 里 [bot] shared_cards = true），连组不动人设卡。".into());
    }
    let mut memory = format!(
        "- {joining}的长期记忆并进组里：新加 {} 条（一模一样的不重复记），一共 {total} 条",
        plan.memories_added
    );
    if total > limit {
        memory += &format!(
            "，超过上限 {limit} 条：⚠️ 删到 {} 条以内之前不会记新的。整理记忆时每个服务器只合并、删改自己服务器记的，别的服务器记的不动，所以最好用 `/dsadmin 长期记忆 删除` 删几条（连之前、连之后都行）",
            limit.saturating_sub(1)
        );
    } else if total == limit && limit > 0 {
        memory += &format!(
            "，正好到上限 {limit} 条：整理记忆时每个服务器只合并、删改自己服务器记的，腾不出地方就记不进新的，可以用 `/dsadmin 长期记忆 删除` 删几条（连之前、连之后都行）"
        );
    }
    lines.push(memory + "。");
    if plan.renumbered {
        lines.push(format!("- {joining}原来的长期记忆会接在组里原来的后面、重新编号：要删哪条，先重新 `/dsadmin 长期记忆 查看`。"));
    }
    let both = plan.cards_kept.saturating_sub(plan.cards_deleted);
    if both > 0 {
        lines.push(format!("- 有 {both} 个人两边都有人设卡：用{winner}那张，{joining}那张存成旧版本。本人用 `/ds-rp 操作:改回上一版` 能换成{joining}那张，原来那张会存成旧版本，再改回上一版就换回去。"));
    }
    if plan.cards_deleted > 0 {
        lines.push(format!("- 有 {} 个人在{winner}那边删掉了卡（删得比{joining}那张新）：{joining}那张只存成旧版本，不顶上去；本人想要的话用 `/ds-rp 操作:改回上一版` 拿回来。", plan.cards_deleted));
    }
    lines.push("- 设置、预算、人设还是各管各的。组里每个服务器的人都可能间接知道别的服务器的事，最好先跟大家说一声。".into());
    lines.push(format!(
        "- 以后退出组时，那个服务器会带走一份组里的{what}（不会分回连起来之前的样子）。"
    ));
    lines.push("- ⚠️ 服务器组还是 Beta 功能，可能还有没发现的问题。还没备份过的话，最好先备份 `data/` 文件夹再连。".into());
    lines.join("\n")
}

pub(super) fn joined(done: &Linked, cfg: &AppConfig, guilds: &Guilds) -> String {
    let joining = guild_name(guilds, done.joining);
    let cards = if cfg.bot.shared_cards {
        "人设卡是所有服务器共用的，没动".to_owned()
    } else if done.cards_kept > 0 {
        format!(
            "人设卡搬过去 {} 张；{} 个人的{joining}那张存成了旧版本（两边都有卡，或者组里删掉了他的卡）",
            done.cards_moved, done.cards_kept
        )
    } else {
        format!("人设卡搬过去 {} 张", done.cards_moved)
    };
    let mut text = format!(
        "已把{joining}连进{}，现在组里有：{}。\n长期记忆并进来 {} 条，组里现在 {} 条；{cards}。",
        group_name(done.group_id),
        guild_list(guilds, &done.members),
        done.memories_added,
        done.memory_total
    );
    if done.renumbered {
        text += &format!(
            "\n{joining}原来的长期记忆接在组里原来的后面，编号变了：要删哪条，先重新 `/dsadmin 长期记忆 查看`。"
        );
    }
    let limit = cfg.engine.memory_max_entries;
    if done.memory_total > limit {
        text += &format!(
            "\n⚠️ 长期记忆超过上限 {limit} 条了：删到 {} 条以内之前不会记新的。整理记忆时每个服务器只合并、删改自己服务器记的，最好用 `/dsadmin 长期记忆 删除` 删几条。",
            limit.saturating_sub(1)
        );
    }
    text
}

pub(super) fn leave(plan: &UnlinkPlan, gid: i64, cfg: &AppConfig, guilds: &Guilds) -> String {
    let (label, what) = (guild_name(guilds, gid), what(cfg));
    let take = if cfg.bot.shared_cards {
        format!(
            "- {label}会带走一份组里现在的长期记忆（{} 条）；人设卡是所有服务器共用的，不动。",
            plan.memories
        )
    } else {
        format!(
            "- {label}会带走一份组里现在的长期记忆（{} 条），和在{label}出现过的人的人设卡（{} 张）；",
            plan.memories, plan.cards_taken
        )
    };
    let mut lines = vec![
        format!("让{label}退出{}？", group_name(plan.group_id)),
        take + "之后各记各的，也不能再翻组里别的服务器的记录。",
    ];
    if plan.cards_moved_out > 0 {
        lines.push(format!(
            "- 其中 {} 个人只在{label}出现过：他们的卡跟着{label}走，从组里拿掉。",
            plan.cards_moved_out
        ));
    }
    match plan.rest.as_slice() {
        [] => {}
        &[last] => lines.push(format!(
            "- 组里只剩{}：组就散了，它留着组里剩下的{what}。",
            guild_name(guilds, last)
        )),
        rest => lines.push(format!(
            "- 组里还剩{}，照样共用。",
            guild_list(guilds, rest)
        )),
    }
    lines.join("\n")
}

pub(super) fn left(done: &Unlinked, cfg: &AppConfig, guilds: &Guilds) -> String {
    let (label, group) = (guild_name(guilds, done.left), group_name(done.group_id));
    let mut text = if cfg.bot.shared_cards {
        format!(
            "{label}已经退出{group}，带走了 {} 条长期记忆（人设卡是所有服务器共用的，没动）。",
            done.memories_copied
        )
    } else {
        format!(
            "{label}已经退出{group}，带走了 {} 张人设卡、{} 条长期记忆。",
            done.cards_copied, done.memories_copied
        )
    };
    if done.cards_moved_out > 0 {
        text += &format!(
            "\n只在{label}出现过的 {} 个人，卡跟着{label}走了（组里不留）。",
            done.cards_moved_out
        );
    }
    if let Some(last) = done.dissolved {
        text += &format!(
            "\n组里只剩{}，组散了：它留着组里剩下的{}自己用。",
            guild_name(guilds, last),
            what(cfg)
        );
    } else if !done.members.is_empty() {
        text += &format!("\n组里还有：{}。", guild_list(guilds, &done.members));
    }
    text
}

fn servers(guilds: &Guilds, channels: &[u64]) -> BTreeSet<u64> {
    let places = channels.iter().filter_map(|&c| locate(guilds, c));
    places.map(|p| p.guild_id).collect()
}

/// 不全在同一个服务器。连成一组的几个服务器算一个。
fn cross(db: &Store, servers: &BTreeSet<u64>) -> Result<bool> {
    let mut scopes = BTreeSet::new();
    for &gid in servers {
        scopes.insert(db.memory_scope(gid as i64)?);
    }
    Ok(scopes.len() > 1)
}

/// 为什么不能连这个频道。能连就返回 None。
pub(super) fn blocked(db: &Store, guilds: &Guilds, cid: u64) -> Result<Option<String>> {
    Ok(match locate(guilds, cid) {
        None => Some(format!(
            "没连成：bot 看不到文字频道 {cid}（删掉了、不是文字频道，或者 bot 不在那个服务器里）。"
        )),
        Some(p) if !p.public => Some(format!(
            "没连成：{}是私密频道（不是所有人都看得到，或者是成人内容频道）：私密频道不能连通。",
            notice_label(guilds, db, cid)?
        )),
        _ => None,
    })
}

pub(super) fn preview_notices(targets: &[NoticeTarget], connecting: bool) -> Vec<String> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut notes: Vec<_> = targets.iter().filter_map(|target| {
        let name = &target.label;
        let note = match target.status {
            NoticeStatus::Disabled if connecting =>
                format!("{name}没开“允许回应”，bot 目前不会处理那里的新消息，也不会发送连通说明。"),
            NoticeStatus::Public(Some(TextAccess::ReadOnly)) if connecting =>
                format!("{name}是只读频道。bot 能看到发言，内容仍会进入共用聊天记录，其他频道的回答可能引用这些内容。bot 无法在这里回复或发送连通说明，请手动告知频道成员。"),
            NoticeStatus::Public(None) if connecting =>
                format!("暂时无法确认 bot 在{name}的权限。能看到的发言仍可能进入共用聊天记录，发送说明也可能失败。"),
            NoticeStatus::Public(None) =>
                format!("暂时无法确认 bot 在{name}的权限，会尝试发送断开说明。"),
            status => format!("{name}不会收到说明（{}）。", status.skip_reason()?),
        };
        Some(format!("⚠️ {note}"))
    }).collect();
    let plan = match (notes.is_empty(), connecting) {
        (false, _) => "- bot 只会尝试在仍公开、允许回应且能发消息的频道发送说明。",
        (true, true) if targets.len() > 2 => "- 组里的频道会收到说明。",
        (true, true) => "- bot 会在这几个频道各发一条说明，让大家知道连通了。",
        (true, false) => "- bot 会在相关的频道各发一条说明。",
    };
    notes.insert(0, plan.to_owned());
    notes
}

/// members 是已经连通的那些，还没有组时是空的。
pub(super) fn connect(
    e: &Engine<'_>,
    ctx: &Context<'_>,
    guilds: &Guilds,
    pair: [u64; 2],
    group: Option<i64>,
    members: &[u64],
) -> Result<String> {
    let label = |cid| notice_label(guilds, ctx.db, cid);
    let mut lines = Vec::new();
    if let Some(group) = group {
        let new = pair.into_iter().find(|c| !members.contains(c));
        let new = new.unwrap_or(pair[0]);
        let newcomer = label(new)?;
        let names = (members.iter().map(|&c| label(c))).collect::<Result<Vec<_>>>()?;
        lines.push(format!(
            "把{newcomer}加进连通{}（{}）？",
            group_name(group),
            names.join("、")
        ));
        lines.push(format!("- {newcomer}也会看到组里已经共用的记录（更早的摘要、已经断开的频道连通期间说过的也算）。"));
        let before = servers(guilds, members);
        let joined = servers(guilds, &[new]);
        let after: BTreeSet<_> = before.union(&joined).copied().collect();
        let closed = |&gid: &u64| {
            let place = Target {
                guild_id: Some(gid),
                ..Default::default()
            };
            e.settings.get("cross_server", place) != Some(&Value::Bool(true))
        };
        if cross(ctx.db, &after)? {
            if !cross(ctx.db, &before)? {
                let cards = if ctx.cfg.bot.shared_cards {
                    ""
                } else {
                    "、附着的人设卡"
                };
                lines.push(format!("- 组里原来都在同一个服务器（或服务器组）：{newcomer}连进来就跨服务器了。共用记录里只有原来那边能看的内容（别的频道带来的近况、能翻的频道名单、翻到的记录、按名字查到的人设卡{cards}）会先拿掉。"));
            }
        } else if joined.difference(&before).any(closed) {
            lines.push(format!("- {newcomer}所在的服务器没开“跨服务器”：共用记录里从服务器组外带来的近况（有的话）会先拿掉（那边平时看不到组外的）。"));
        }
    } else {
        lines.push(format!("把{}和{}连通？", label(pair[0])?, label(pair[1])?));
    }
    for text in [
        "- 连通以后几个频道共用一份聊天记录：在哪个频道叫它，它都知道别的频道在聊什么（记录里写明是哪个服务器、哪个频道的）。它只在被叫（或者主动发言）的那个频道说话，不会跑到别的频道去。",
        "- 连通之前各频道的旧聊天不给别的频道看（每个频道自己还记得）；私信记忆不带进来。",
        "- 人设、设置、预算还是各管各的；@ 人只认那个服务器里的人。",
        "- 以后断开时，每个频道留下连通期间自己这边的聊天。",
        "- ⚠️ 连通是 Beta 功能。共用的记录长得快，压缩得也勤，费用会比各聊各的高一些。还没备份过的话，最好先备份 `data/` 文件夹。",
    ] {
        lines.push(text.to_owned());
    }
    Ok(lines.join("\n"))
}

pub(super) fn disconnect(
    db: &Store,
    guilds: &Guilds,
    cid: u64,
    group: i64,
    members: &[u64],
) -> Result<String> {
    // 自己那份在连通期间被旧版本写过：断开时拿不回连通期间的聊天，编号会撞上。
    let stale = db.stale_syncs()?;
    let lost = |cid: u64| stale.contains(&(cid as i64));
    let label = |cid| notice_label(guilds, db, cid);
    let me = label(cid)?;
    let rest: Vec<_> = members.iter().copied().filter(|&c| c != cid).collect();
    let mut lines = vec![format!("让{me}断开连通{}？", group_name(group))];
    lines.push(if lost(cid) {
        let kept = if rest.len() == 1 {
            ""
        } else {
            "（组里还留着）"
        };
        format!("- ⚠️ {me}自己那份记录在连通期间被旧版本写过：这次连通期间的聊天拿不回去（编号会撞上），断开后它只记得连通之前的{kept}。")
    } else {
        format!("- {me}把共用记录里自己这次连通期间的聊天（这里说的、它在这里回的）带回去接着用；别的频道说的不带走，共用记录更早的摘要也不带走（里面有别的频道的事）。")
    });
    if let &[last] = rest.as_slice() {
        let name = label(last)?;
        lines.push(if lost(last) {
            format!("- 组里只剩{name}：组就散了，共用的记录（连同更早的摘要）删掉。⚠️ 它自己那份记录在连通期间被旧版本写过，拿不回连通期间的聊天。")
        } else {
            format!("- 组里只剩{name}：组就散了，它也拿回自己那部分，共用的记录（连同更早的摘要）删掉。")
        });
    } else {
        let names = (rest.iter().map(|&c| label(c))).collect::<Result<Vec<_>>>()?;
        lines.push(format!("- 组里还剩{}，照样共用（{me}连通期间说过的，它们还记得；要让它们也忘掉，在{me}用 `/dsadmin 清空记忆`）。", names.join("、")));
    }
    Ok(lines.join("\n"))
}

/// names 是断开之前记下的名字，stale 是断开之前查的：断开以后都查不到了。
pub(super) fn disconnected(
    names: &[(u64, String)],
    cid: u64,
    group: i64,
    (left, rest): (&[i64], &[i64]),
    stale: &[i64],
) -> String {
    let join = |ids: &[i64]| {
        let known = names.iter().filter(|(c, _)| ids.contains(&(*c as i64)));
        super::join(known.map(|(_, n)| n.as_str()))
    };
    let (lost, took): (Vec<i64>, Vec<i64>) = left.iter().partition(|c| stale.contains(c));
    if !rest.is_empty() {
        let done = if lost.is_empty() {
            "拿回了自己那部分聊天"
        } else {
            "它自己那份记录在连通期间被旧版本写过，没拿回连通期间的聊天"
        };
        return format!(
            "{}已经断开连通{}，{done}；组里还有：{}。",
            join(&[cid as i64]),
            group_name(group),
            join(rest)
        );
    }
    let mut text = format!("连通{} 散了，共用的记录删掉了。", group_name(group));
    if !took.is_empty() {
        text += &format!("{}拿回了自己那部分聊天。", join(&took));
    }
    if !lost.is_empty() {
        text += &format!(
            "{}自己那份记录在连通期间被旧版本写过，没拿回连通期间的聊天。",
            join(&lost)
        );
    }
    text
}
