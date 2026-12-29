//! 主人面板的各页。按钮编号写成 p8owner:<范围>:<做什么>:<参数…>，范围是 all 或者服务器的编号。
use super::{Guilds, available, channels, locate, notice_label, specs, texts};
use crate::{
    config::{Kind, Level, Spec, format_value},
    discord::{
        commands::{Context, estimate_note},
        id,
        naming::safe,
        pages::{self, Click, List, head},
        ui::{self, Style, Tone},
    },
    engine::{Engine, budget::Budget},
    settings::{Context as Room, Scope},
    store::groups::group_name,
    textutil::{discord_safe, one_line},
};
use rusqlite::Result;
use serde_json::Value;
use std::collections::HashMap;

pub(super) const PREFIX: &str = "p8owner:";
/// 首页最多写几个服务器的花费，选单里最多列几个服务器。更多的在「各服务器」里翻。
const SHOWN: usize = 8;
const PLACES: usize = ui::OPTIONS - 1;

/// 上一版的按钮编号里没有范围这一段，认不出来。
pub(super) fn click(custom_id: &str) -> Option<(&str, Click<'_>)> {
    let (code, what) = custom_id.strip_prefix(PREFIX)?.split_once(':')?;
    let ours = code == "all" || code.parse::<u64>().is_ok();
    ours.then(|| (code, Click::of(what)))
}

/// 正在改哪里：一个服务器，或者全局默认。
#[derive(Clone, Copy)]
pub(super) struct At<'a> {
    pub guilds: &'a Guilds,
    pub guild: Option<u64>,
}

impl<'a> At<'a> {
    /// 服务器已经不在了就是 None。
    pub fn new(guilds: &'a Guilds, code: &str) -> Option<Self> {
        let guild = match code {
            "all" => None,
            _ => Some(code.parse().ok().filter(|&g| available(guilds, g))?),
        };
        Some(Self { guilds, guild })
    }

    pub fn scope(&self) -> Scope {
        self.guild.map_or(Scope::Global, Scope::Guild)
    }

    pub fn place(&self) -> String {
        match self.guild {
            Some(gid) => name(self.guilds, gid),
            None => "全局默认".into(),
        }
    }

    fn room(&self) -> Room {
        Room {
            guild_id: self.guild,
            ..Room::default()
        }
    }

    fn prefix(&self) -> String {
        let code = self.guild.map_or("all".into(), |gid| gid.to_string());
        format!("{PREFIX}{code}:")
    }

    pub fn id(&self, what: &str) -> String {
        self.prefix() + what
    }

    fn button(&self, what: &str, label: &str, style: Style) -> Value {
        ui::button(self.id(what), label, style)
    }

    fn back(&self) -> Value {
        pages::back(&self.prefix())
    }
}

/// 选单、弹窗里的名字。写进正文要再过一遍 safe。
fn name(guilds: &Guilds, gid: u64) -> String {
    let name = guilds.get(&gid).and_then(|g| g["name"].as_str());
    name.map_or_else(|| gid.to_string(), |s| one_line(s, 60))
}

/// 今天花了多少。
struct Costs {
    day: String,
    spend: HashMap<i64, f64>,
    limit: f64,
}

impl Costs {
    fn today(e: &Engine<'_>, ctx: &Context<'_>) -> Result<Self> {
        let day = Budget::new(ctx.db, ctx.cfg)?.day(ctx.now)?;
        Ok(Self {
            spend: ctx.db.spend_by_guild(&day)?.into_iter().collect(),
            limit: number(e, "global_daily_budget_usd", None),
            day,
        })
    }

    fn total(&self) -> String {
        // 不用 sum：一笔都没有时它给的是 -0.0，写出来带着负号。
        let spent = self.spend.values().fold(0., |sum, cost| sum + cost);
        format!(
            "今天（{}）一共花了 **${spent:.4}**，全局上限 ${}",
            self.day, self.limit
        )
    }

    fn of(&self, gid: u64) -> f64 {
        self.spend.get(&(gid as i64)).copied().unwrap_or_default()
    }

    /// 花得多的排前面。
    fn order(&self, guilds: &Guilds) -> Vec<u64> {
        let mut all: Vec<_> = guilds.keys().copied().collect();
        all.sort_by(|a, b| self.of(*b).total_cmp(&self.of(*a)));
        all
    }

    fn row(&self, e: &Engine<'_>, ctx: &Context<'_>, guilds: &Guilds, gid: u64) -> Result<String> {
        let stats = ctx.db.day_stats(&self.day, Some(gid as i64), None)?;
        let hit = stats.hit_rate;
        let hit = hit.map_or_else(String::new, |p| format!(" · 命中率 {:.0}%", p * 100.));
        let group = ctx.db.group_of(gid as i64)?;
        let group = group.map_or_else(String::new, |g| format!(" · {}", group_name(g)));
        Ok(format!(
            "**{}**：${:.4} / ${} · 调用 {} 次{}{hit}{group}",
            safe(&name(guilds, gid)),
            self.of(gid),
            number(e, "daily_budget_usd", Some(gid)),
            stats.calls,
            estimate_note(stats.estimates)
        ))
    }
}

fn number(e: &Engine<'_>, key: &str, guild_id: Option<u64>) -> f64 {
    let room = Room {
        guild_id,
        ..Room::default()
    };
    let value = e.settings.get(key, room).and_then(Value::as_f64);
    value.unwrap_or_default()
}

pub(super) fn home(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let costs = Costs::today(e, ctx)?;
    let mut lines = vec![costs.total()];
    if e.paused(ctx.now) {
        lines.push("⚠️ DeepSeek 调用暂停中（余额不足或 key 无效，详见日志）".into());
    }
    let order = match at.guild {
        Some(gid) => vec![gid],
        None => costs.order(at.guilds),
    };
    for &gid in order.iter().take(SHOWN) {
        lines.push(costs.row(e, ctx, at.guilds, gid)?);
    }
    if order.len() > SHOWN {
        let more = order.len() - SHOWN;
        lines.push(format!("-# 还有 {more} 个服务器，点「各服务器」看"));
    }
    let hint = match at.guild {
        Some(_) => "只改这个服务器，没单独设过的跟着全局默认",
        None => "改了马上生效，单独设过的服务器不跟着变",
    };
    let title = format!("主人面板 · {}", discord_safe(&at.place()));
    let mut blocks = vec![
        head(&title, notice, hint),
        ui::text(lines.join("\n")),
        places(at),
    ];
    for (level, hint) in [
        (Level::Owner, "要改哪一项：花费、上网、文件……（只有你能改）"),
        (Level::Admin, "要改哪一项：回应、主动发言……（管理员也能改）"),
    ] {
        let items = specs()
            .filter(|s| s.level == level && find(at, s.key).is_some())
            .map(|s| {
                let label = format!("{}：{}", s.label, show(e, at.room(), s));
                ui::option(s.key, &label, s.help)
            })
            .collect();
        let verb = if level == Level::Owner {
            "mine"
        } else {
            "more"
        };
        blocks.push(ui::select(at.id(verb), hint, items));
    }
    let mut buttons = vec![
        at.button("news", "发公告", Style::Plain),
        at.button("groups", "服务器组", Style::Plain),
        at.button("links", "连通频道", Style::Plain),
    ];
    if at.guilds.len() > SHOWN {
        buttons.push(at.button("cost:0", "各服务器", Style::Plain));
    }
    buttons.push(at.button("card", "删除人设卡", Style::Danger));
    blocks.push(ui::row(buttons));
    Ok(blocks)
}

/// 改哪里：全局默认，或者一个服务器。
fn places(at: &At<'_>) -> Value {
    let mut all = by_name(at.guilds);
    if let Some(gid) = at.guild {
        // 服务器太多、列不下的时候，正在改的那个总要在。
        all.sort_by_key(|(g, _)| *g != gid);
    }
    let option = |code: String, name: &str, about: &str, chosen: bool| {
        let mut item = ui::option(code, &format!("改哪里：{name}"), about);
        item["default"] = chosen.into();
        item
    };
    let whole = "管所有没有单独设过的服务器";
    let mut options = vec![option("all".into(), "全局默认", whole, at.guild.is_none())];
    options.extend((all.iter().take(PLACES)).map(|(gid, name)| {
        let about = format!("只管这个服务器（ID {gid}）");
        option(gid.to_string(), name, &about, at.guild == Some(*gid))
    }));
    ui::select(at.id("go"), "改哪里", options)
}

fn by_name(guilds: &Guilds) -> Vec<(u64, String)> {
    let here = guilds.keys().filter(|&&gid| available(guilds, gid));
    let mut all: Vec<_> = here.map(|&gid| (gid, name(guilds, gid))).collect();
    all.sort_by_cached_key(|(_, name)| name.to_lowercase());
    all
}

pub(super) fn costs(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    page: usize,
) -> Result<Vec<Value>> {
    let costs = Costs::today(e, ctx)?;
    let order = costs.order(at.guilds);
    let rows = order.iter().map(|&gid| costs.row(e, ctx, at.guilds, gid));
    let list = List {
        verb: "cost",
        title: "各服务器".into(),
        about: vec![costs.total()],
        lines: rows.collect::<Result<_>>()?,
        picks: (order.iter())
            .map(|&gid| (gid.to_string(), name(at.guilds, gid)))
            .collect(),
        hint: "改哪个服务器的参数",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

/// 在这里能改的那一项。全局预算只管所有服务器加起来，不能单独设。
pub(super) fn find(at: &At<'_>, key: &str) -> Option<&'static Spec> {
    let whole = at.guild.is_none();
    specs().find(|s| s.key == key && (whole || s.key != "global_daily_budget_usd"))
}

pub(super) fn show(e: &Engine<'_>, room: Room, spec: &Spec) -> String {
    let value = e.settings.get(spec.key, room);
    value.map_or_else(|| "未设置".into(), |v| format_value(spec, v))
}

pub(super) fn item(at: &At<'_>, e: &Engine<'_>, key: &str, notice: &str) -> Option<Vec<Value>> {
    let spec = find(at, key)?;
    let own = e.settings.overrides(at.scope()).get(key).cloned();
    let from = match (&own, at.guild) {
        (Some(_), None) => "你设的",
        (Some(_), Some(_)) => "这个服务器单独设的",
        (None, None) => "默认",
        (None, Some(_)) => "跟着全局默认",
    };
    let range = match spec.kind {
        Kind::Int(_, low, high) => format!("，能填 {low}～{high}"),
        Kind::Float(_, low, high) => format!("，能填 {low}～{high}"),
        _ => String::new(),
    };
    let now = discord_safe(&show(e, at.room(), spec));
    let mut lines = vec![
        discord_safe(spec.help),
        format!("现在：**{now}**（{from}{range}）"),
    ];
    lines.extend(apart(at, e, spec));
    if spec.level == Level::Admin && !matches!(key, "dm" | "dm_memory" | "cross_server") {
        lines.push("-# 类别、频道单独设过的，以它们为准".into());
    }
    let (last, above) = match at.guild {
        None => ("默认", e.settings.default_of(key)),
        Some(_) => ("跟着全局默认", e.settings.get(key, Room::default())),
    };
    let above = above.map_or_else(String::new, |v| format_value(spec, v));
    let last = format!("{last}（{}）", above.trim_matches(['（', '）']));
    let title = format!("{} · {}", spec.label, discord_safe(&at.place()));
    Some(vec![
        head(&title, notice, ""),
        ui::text(lines.join("\n")),
        pages::values(&at.prefix(), spec, own.as_ref(), Some(&last)),
        ui::row(vec![at.back()]),
    ])
}

/// 看全局默认的时候，写明哪些服务器单独设过，改了也不跟着变。
fn apart(at: &At<'_>, e: &Engine<'_>, spec: &Spec) -> Option<String> {
    if at.guild.is_some() {
        return None;
    }
    let mut all = Vec::new();
    for (gid, name) in by_name(at.guilds) {
        if let Some(value) = e.settings.overrides(Scope::Guild(gid)).get(spec.key) {
            let value = discord_safe(&format_value(spec, value));
            all.push(format!("{}（{value}）", safe(&name)));
        }
    }
    let more = match all.len() {
        0 => return None,
        n if n > SHOWN => format!("等 {n} 个"),
        _ => String::new(),
    };
    all.truncate(SHOWN);
    Some(format!(
        "单独设过、不跟着变的服务器：{}{more}",
        all.join("、")
    ))
}

pub(super) fn ask(at: &At<'_>, e: &Engine<'_>, key: &str) -> Option<Value> {
    let spec = find(at, key)?;
    let now = e.settings.get(key, at.room());
    pages::fill(&at.prefix(), spec, now, &at.place())
}

pub(super) fn card_form(at: &At<'_>) -> Value {
    let user = ui::field(
        "用户 ID",
        "在 Discord 设置里打开开发者模式，右键点那个人，选“复制用户 ID”",
        ui::input("user", "", 25, true),
    );
    ui::form(at.id("card-who"), "删除人设卡", vec![user])
}

/// 发到哪里。写和发的那几页在 runtime 里。
pub(super) fn news(at: &At<'_>) -> Vec<Value> {
    let to = |code: &str, label| ui::button(format!("news:open:{code}"), label, Style::Plain);
    vec![
        head("发公告", "", "写好以后先给你看一遍，再点一次才会发"),
        ui::text(
            "**服务器**：发到各服务器在 `/dsadmin` 里选好的公告频道，没选的跳过\n\
             **私信**：发给最近私信过它、没说不收的人\n\
             **都发**：两边都发一份",
        ),
        ui::row(vec![
            at.back(),
            to("server", "发到服务器"),
            to("dm", "发到私信"),
            to("all", "都发"),
        ]),
    ]
}

pub(super) fn groups(
    at: &At<'_>,
    e: &Engine<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let mut buttons = vec![at.back(), at.button("join:0:0", "连起来", Style::Plain)];
    if !ctx.db.groups()?.is_empty() {
        buttons.push(at.button("leave:0", "退出", Style::Plain));
    }
    Ok(vec![
        head("服务器组（Beta）", notice, ""),
        ui::text(texts::groups(e, ctx, at.guilds)?),
        ui::row(buttons),
    ])
}

pub(super) fn links(at: &At<'_>, ctx: &Context<'_>, notice: &str) -> Result<Vec<Value>> {
    let mut buttons = vec![at.back(), at.button("side:0:0", "连通频道", Style::Plain)];
    if !ctx.db.syncs()?.is_empty() {
        buttons.push(at.button("unlink:0", "断开", Style::Plain));
    }
    Ok(vec![
        head("连通的频道（Beta）", notice, ""),
        ui::text(texts::syncs(ctx, at.guilds)?),
        ui::row(buttons),
    ])
}

/// 一行字和选单里的名字一起写。
fn listed(value: u64, name: String, mark: &str) -> (String, (String, String)) {
    let line = format!("{}{mark}", discord_safe(&name));
    (line, (value.to_string(), name + mark))
}

/// 连成一组：先选要连进来的，再选连到哪里。first 是已经选好的那个，还没选就是 0。
pub(super) fn join(at: &At<'_>, ctx: &Context<'_>, page: usize, first: u64) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for (gid, name) in by_name(at.guilds) {
        if gid != first {
            let group = ctx.db.group_of(gid as i64)?;
            let mark = group.map_or_else(String::new, |g| format!(" · {}", group_name(g)));
            rows.push(listed(gid, name, &mark));
        }
    }
    let (lines, picks) = rows.into_iter().unzip();
    let (title, about, hint) = if first == 0 {
        (
            "连进来的是哪个服务器？".to_owned(),
            "它的长期记忆和人设卡会并进另一边。下一步再选连到哪里。",
            "选要连进来的服务器",
        )
    } else {
        (
            format!("{}连到哪里？", safe(&name(at.guilds, first))),
            "选已经在组里的，就是加进那个组。下一步会先写清楚会怎样，再点一次才连。",
            "选连到哪个服务器",
        )
    };
    let list = List {
        verb: "join",
        tail: format!(":{first}"),
        from: "groups",
        title,
        about: vec![about.into()],
        lines,
        picks,
        hint,
        empty: "没有别的服务器可以选。",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

/// 在组里的服务器，bot 已经不在的也能退出。
pub(super) fn leave(at: &At<'_>, ctx: &Context<'_>, page: usize) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for (group, members) in ctx.db.groups()? {
        let mark = format!(" · {}", group_name(group));
        for gid in members {
            rows.push(listed(gid as u64, name(at.guilds, gid as u64), &mark));
        }
    }
    let (lines, picks) = rows.into_iter().unzip();
    let list = List {
        verb: "leave",
        from: "groups",
        title: "让哪个服务器退出？".into(),
        about: vec!["它会带走一份组里现在的内容。".into()],
        lines,
        picks,
        hint: "选要退出的服务器",
        empty: "还没有服务器组。",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

/// 连通频道的四步：选服务器、选频道，再选另一边的服务器和频道。first 是已经选好的频道，还没选就是 0。
pub(super) fn side(at: &At<'_>, ctx: &Context<'_>, page: usize, first: u64) -> Result<Vec<Value>> {
    let rows = by_name(at.guilds).into_iter().map(|(gid, name)| {
        let count = rooms(at.guilds, gid).len();
        listed(gid, name, &format!(" · {count} 个能连的频道"))
    });
    let (lines, picks) = rows.unzip();
    let list = List {
        verb: "side",
        tail: format!(":{first}"),
        from: "links",
        title: asked(at, ctx, first)?,
        about: vec!["先选它在哪个服务器。".into()],
        lines,
        picks,
        hint: "选服务器",
        empty: "没有服务器可以选。",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

pub(super) fn room(
    at: &At<'_>,
    ctx: &Context<'_>,
    page: usize,
    gid: u64,
    first: u64,
) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for (cid, name) in rooms(at.guilds, gid) {
        if cid != first {
            let sync = ctx.db.sync_of(cid as i64)?;
            let mark = sync.map_or_else(String::new, |s| format!(" · 连通{}", group_name(s)));
            rows.push(listed(cid, format!("#{name}"), &mark));
        }
    }
    let (lines, picks) = rows.into_iter().unzip();
    let list = List {
        verb: "room",
        tail: format!(":{gid}:{first}"),
        from: "links",
        title: asked(at, ctx, first)?,
        about: vec![format!(
            "{}里所有人都看得到的文字频道，私密频道不能连通。",
            safe(&name(at.guilds, gid))
        )],
        lines,
        picks,
        hint: "选频道",
        empty: "这个服务器没有能连通的频道。",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

fn asked(at: &At<'_>, ctx: &Context<'_>, first: u64) -> Result<String> {
    Ok(match first {
        0 => "连通哪个频道？".into(),
        cid => format!("{}和哪个频道连通？", notice_label(at.guilds, ctx.db, cid)?),
    })
}

/// 公开的文字频道，和 Discord 左边的顺序一样：没有类别的在最前面，然后一个类别一个类别排。
fn rooms(guilds: &Guilds, gid: u64) -> Vec<(u64, String)> {
    let order = |ch: &Value| ch["position"].as_i64().unwrap_or(0);
    let all = guilds.get(&gid).map(|g| &g["channels"]);
    let all: Vec<_> = all
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let above = |ch: &Value| {
        let parent = id(&ch["parent_id"])?;
        let category = all.iter().find(|c| id(&c["id"]) == Some(parent))?;
        Some((order(category), parent))
    };
    let mut found: Vec<_> = channels(guilds)
        .filter(|(cid, g, _)| {
            id(&g["id"]) == Some(gid) && locate(guilds, *cid).is_some_and(|p| p.public)
        })
        .map(|(cid, _, ch)| {
            let name = one_line(ch["name"].as_str().unwrap_or("没有名字"), 60);
            ((above(ch), order(ch), cid), name)
        })
        .collect();
    found.sort();
    found
        .into_iter()
        .map(|((.., cid), name)| (cid, name))
        .collect()
}

/// 连着的频道，私密了、看不到了的也能断开。
pub(super) fn unlink(at: &At<'_>, ctx: &Context<'_>, page: usize) -> Result<Vec<Value>> {
    let (mut lines, mut picks) = (Vec::new(), Vec::new());
    for (sync, members) in ctx.db.syncs()? {
        for cid in members {
            let label = notice_label(at.guilds, ctx.db, cid as u64)?;
            let label = format!("{label} · 连通{}", group_name(sync));
            picks.push((cid.to_string(), label.clone()));
            lines.push(label);
        }
    }
    let list = List {
        verb: "unlink",
        from: "links",
        title: "断开哪个频道？".into(),
        about: vec!["它会拿回连通期间自己这边的聊天。".into()],
        lines,
        picks,
        hint: "选要断开的频道",
        empty: "还没有连通的频道。",
        ..List::default()
    };
    Ok(list.view(&at.prefix(), page, ""))
}

/// 要紧的操作先写清楚会怎样，再点一次才办。from 是取消以后回到哪一页。
pub(super) fn sure(
    at: &At<'_>,
    (title, from, label): (&str, &str, &str),
    text: &str,
    key: u64,
) -> Value {
    let (no, yes) = (at.id(from), at.id(&format!("yes:{key}")));
    let blocks = pages::confirm(title, text, (&no, "‹ 取消，返回"), (&yes, label));
    ui::panel(true, Tone::Danger, blocks)
}
